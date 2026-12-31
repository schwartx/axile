use super::*;
use crate::runtime::quota::charge::{Attempt, Waiting};
use crate::runtime::quota::session::Scope;
use crate::runtime::{broker::Broker, ledger::Ledger, price::validation::Validation};
use axile_accounting::activity;
use std::{collections::BTreeSet, sync::Arc};

// 到达时判断该帧是否有效，成交时间决定它适用的保护数量。委托价格仍在发送前重新查询。
pub(super) struct Observation {
    at: i64,
    stamp: i64,
    price: f64,
}

const PRICE_LIMIT: usize = 8192;

impl Book {
    // 不依赖柜台在途列表。已撤委托可能先从列表消失，必须保留精确编号直到逐笔也核清。
    fn pending_checks(
        &self,
        account_key: &str,
        now: i64,
        idle: Option<&Resident>,
    ) -> BTreeSet<axile_accounting::resident::Key> {
        let mut keys = BTreeSet::new();
        let mut symbols = HashSet::new();
        for g in self.groups.values() {
            if !g.active()
                || g.imported
                || g.bound_key != account_key
                || self.sending.contains(&g.id)
                || self.recovering.contains_key(&g.symbol)
            {
                continue;
            }
            if idle.is_some() {
                symbols.insert(g.symbol.as_str());
            }
            if g.unknown_send || g.awaiting_fills {
                keys.extend(g.live_ids().into_iter().map(|id| (g.symbol.clone(), id)));
                continue;
            }
            if let Some(id) = &g.uncertain_cancel {
                keys.insert((g.symbol.clone(), id.clone()));
            }
            if let Some(id) = g.overdue_exit(now).and_then(|e| e.order_id.as_ref()) {
                keys.insert((g.symbol.clone(), id.clone()));
            }
        }
        // 普通调仓的平仓委托也会影响保护可用量。执行期间由原 Driver 核对。
        if let Some(ledger) = idle {
            keys.extend(
                ledger
                    .order_gaps()
                    .filter(|k| symbols.contains(k.0.as_str()))
                    .cloned(),
            );
        }
        keys
    }

    fn price_session(&mut self, generation: u64) {
        if self.price_generation != generation {
            // 留下正在提交的组占位，旧会话的行情不能跨代回放。
            self.prices.values_mut().for_each(VecDeque::clear);
            self.price_generation = generation;
        }
    }

    pub(in crate::runtime) fn quote(
        &mut self,
        a: &Account,
        q: &PriceData,
        v: &Validation,
        at: i64,
    ) {
        self.price_session(a.generation.load(Ordering::Acquire));
        let symbol = &q.row.0;
        let mut revoke = false;
        for g in self.groups.values().filter(|g| {
            &g.symbol == symbol && !g.imported && g.clear_id.is_empty() && g.winner.is_none()
        }) {
            let Ok(price) = g.checked_price(q, v) else {
                continue;
            };
            let sample = Observation {
                at,
                stamp: q.timestamp,
                price,
            };
            // 还不能确认保护数量时按组积压。已接管的组由工作线程继续核对。
            if self.sending.contains(&g.id)
                || self.recovering.contains_key(symbol)
                || self.unsaved.iter().any(|row| row.id == g.id)
                || g.blocks_orders(at)
                || self.prices.contains_key(&g.id)
            {
                let prices = self.prices.entry(g.id.clone()).or_default();
                if prices.len() <= PRICE_LIMIT {
                    prices.push_back(sample);
                }
                continue;
            }
            // 与发送登记共用保护锁。只在内存中锁定触发，柜台回调不写数据库、不报撤单。
            let next = if g.entry_done {
                let Some(next) = g.decision(at, Some((sample.stamp, sample.price))) else {
                    continue;
                };
                next
            } else {
                // 同批新成交可能改变止损线，沿用回放时的逐笔边界。
                let mut next = g.clone();
                let mut prices = VecDeque::from([sample]);
                next.apply_prices(&a.ledger, &a.key, at, &mut prices);
                if !prices.is_empty() {
                    self.prices.insert(g.id.clone(), prices);
                }
                next
            };
            revoke |= next.lock_decision(a, at, &mut self.unsaved);
        }
        if revoke {
            a.residents
                .invalidate_decisions(|s| s == symbol, Some(a.clock.time_us()));
        }
        a.conditional.wake.notify_one();
    }

    // 版本或主单回执已确定，立即按到达顺序判断暂存行情。下一笔拆单只需等真正未核清的组。
    pub(super) fn resume_prices(&mut self, a: &Account, g: &Group) {
        if !self.prices.contains_key(&g.id) || self.sending.contains(&g.id) {
            return;
        }
        self.price_session(a.generation.load(Ordering::Acquire));
        let now = a.clock.ms();
        if self.recovering.contains_key(&g.symbol) || g.blocks_orders(now) {
            return;
        }
        let Some(mut prices) = self.prices.remove(&g.id).filter(|q| !q.is_empty()) else {
            return;
        };
        let mut next = g.clone();
        next.apply_prices(&a.ledger, &a.key, now, &mut prices);
        if !prices.is_empty() {
            self.prices.insert(g.id.clone(), prices);
        }
        if next.lock_decision(a, now, &mut self.unsaved) {
            a.residents
                .invalidate_decisions(|s| s == g.symbol, Some(a.clock.time_us()));
        }
    }
}

impl Group {
    fn lock_decision(mut self, a: &Account, at: i64, pending: &mut Vec<Group>) -> bool {
        if !self.blocks_orders(at) {
            return false;
        }
        let run = a.execution_frame();
        if run.kind != "clear_positions" {
            self.record_takeover(at, run.execution_id.as_deref());
        }
        pending.push(self);
        true
    }

    fn apply_prices(
        &mut self,
        ledger: &Ledger,
        account_key: &str,
        now: i64,
        prices: &mut VecDeque<Observation>,
    ) {
        if self.bound_key != account_key {
            prices.clear();
            self.block(now, "账户连接配置已变更，请核对保护归属");
            return;
        }
        if prices.len() > PRICE_LIMIT {
            prices.clear();
            self.block(now, "本组行情积压超限，需重新核对触发条件");
        }
        self.reconcile_with_prices(&ledger.lock(), now, prices);
        if self.awaiting_fills && !self.entry_done {
            return;
        }
        for p in prices.drain(..) {
            self.evaluate(p.at, Some((p.stamp, p.price)));
        }
    }

    fn collect(
        &mut self,
        book: &Resident,
        now: i64,
        id: &str,
        opening: bool,
        prices: &mut VecDeque<Observation>,
    ) -> bool {
        let key = (self.symbol.clone(), id.to_owned());
        // 缺逐笔时无法确定这一帧对应的均价。整批保留到成交边界可信后再排序。
        if opening && book.missing_trades(&key) {
            self.awaiting_fills = true;
            return false;
        }
        let expected = if opening == self.long {
            activity::BUY
        } else {
            activity::SELL
        };
        let mut trades = book.order_trades(key.clone());
        if opening && !prices.is_empty() {
            trades.sort_by_key(|(_, (_, time, ..), _)| model::fill_ms(time));
        }
        for ((_, day, exchange, trade), (order, time, quantity, price, _), info) in trades {
            if order != id
                || info.weak_identity
                || (!info.direction.is_empty() && info.direction != expected)
                || trade.trim().is_empty()
            {
                self.block(now, "成交归属或方向未核清");
                return false;
            }
            // 同批中较早的行情属于上一次成交均价，先判定它，再重算阈值。
            if opening && !prices.is_empty() {
                let boundary = model::fill_ms(&time).unwrap_or(now);
                while prices.front().is_some_and(|p| p.stamp < boundary) {
                    let p = prices.pop_front().unwrap();
                    self.evaluate(p.at, Some((p.stamp, p.price)));
                }
            }
            self.fill(
                now,
                pb::ConditionalFill {
                    order_id: order,
                    trade_id: format!("{day}/{exchange}/{trade}"),
                    quantity,
                    price,
                    opening,
                    time,
                },
            );
        }
        let Some(row) = book.terminal_order(&key) else {
            // 发送超时后取得真实在途回报才恢复跟踪。预登记编号本身不是柜台回执。
            if self.unknown_send
                && book.order(&key).is_some_and(|row| {
                    matches!(
                        row.status.as_str(),
                        activity::PENDING | activity::PARTIALLY_FILLED
                    ) && row.info.direction == expected
                })
            {
                self.unknown_send = false;
                self.log(now, format!("已核实在途委托 {id}"));
            }
            return false;
        };
        let sum: f64 = self
            .fills
            .iter()
            .filter(|f| f.order_id == id && f.opening == opening)
            .map(|f| f.quantity)
            .sum();
        if row.filled > sum + EPS {
            self.awaiting_fills = true;
            return false;
        }
        if row.info.direction != expected || (row.filled - sum).abs() > EPS {
            self.block(now, "委托终态与逐笔成交尚未核清");
            return false;
        }
        // 整户清仓撤掉在途退出后，余量由清仓交接统一核定。拒单仍需单独核查。
        let recalled = !self.clear_id.is_empty() && row.status == activity::CANCELED;
        if !opening && row.status != activity::FILLED && !recalled && self.remaining > EPS {
            let reason = format!("退出委托 {id} 未全部成交，剩余 {} 待核对", self.remaining);
            self.log(now, &reason);
            self.exit_issue = Some(reason);
        }
        true
    }
    pub(super) fn reconcile(&mut self, book: &Resident, now: i64) {
        self.reconcile_with_prices(book, now, &mut VecDeque::new())
    }
    fn reconcile_with_prices(
        &mut self,
        book: &Resident,
        now: i64,
        prices: &mut VecDeque<Observation>,
    ) {
        self.awaiting_fills = false;
        if let Some((id, _)) = &self.cancel_backoff {
            if book
                .terminal_order(&(self.symbol.clone(), id.clone()))
                .is_some()
            {
                self.cancel_backoff = None;
            }
        }
        if let Some(id) = &self.uncertain_cancel {
            let key = (self.symbol.clone(), id.clone());
            if book.missing_trades(&key) {
                self.awaiting_fills = true;
            } else if book.terminal_order(&key).is_some() {
                self.log(now, format!("已确认撤单终态 {id}"));
                self.uncertain_cancel = None;
                self.cancel_rejected = false;
            }
        }
        if !self.entry_done {
            if self.parent.is_empty() {
                self.block(now, "主单回执未知，禁止重发");
                return;
            }
            if self.collect(book, now, &self.parent.clone(), true, prices) {
                self.unknown_send = false;
                self.entry_terminal(now)
            }
        }
        if let Some(intent) = self.exits.last().filter(|x| !x.terminal).cloned() {
            let Some(id) = intent.order_id else {
                self.block(now, "退出委托回执未知，禁止重发");
                return;
            };
            let done = self.collect(book, now, &id, false, prices);
            let filled: f64 = self
                .fills
                .iter()
                .filter(|f| !f.opening && f.order_id == id)
                .map(|f| f.quantity)
                .sum();
            self.pending = if done {
                0.
            } else {
                (intent.quantity - filled).max(0.)
            };
            if done {
                self.unknown_send = false;
                self.exits.last_mut().unwrap().terminal = true
            }
            if self.closed > EPS && self.reason.is_empty() {
                if let Some(i) = self.winner {
                    self.orders[i].state = State::Partial
                }
            }
        }
        if self.winner.is_some() && self.remaining <= EPS && self.clear_id.is_empty() {
            self.finish(now, State::Invalidated, "保护数量已平仓")
        }
    }
    fn overdue_exit(&self, now: i64) -> Option<&model::Intent> {
        self.exits
            .last()
            .filter(|e| !e.terminal && now - e.created_ms >= 30_000)
    }
    fn live_ids(&self) -> Vec<String> {
        let mut ids = vec![];
        if !self.entry_done && !self.parent.is_empty() {
            ids.push(self.parent.clone())
        }
        ids.extend(
            self.exits
                .iter()
                .filter(|i| !i.terminal)
                .filter_map(|i| i.order_id.clone()),
        );
        for order in self
            .uncertain_cancel
            .iter()
            .chain(self.cancel_backoff.as_ref().map(|(id, _)| id))
        {
            if !ids.contains(order) {
                ids.push(order.clone())
            }
        }
        ids
    }
    fn checked_price(&self, q: &PriceData, v: &Validation) -> Result<f64> {
        if q.valuation_reference || q.price_tick.is_some_and(|n| (n - self.tick).abs() > EPS) {
            return Err(Error::unavailable("行情基准或最小变价单位无效"));
        }
        if let Some(reason) = v.error(
            &self.symbol,
            Some(q),
            match self.basis {
                Basis::Last => "sizing",
                Basis::Bid => "bid",
                Basis::Ask => "ask",
            },
        ) {
            return Err(Error::unavailable(reason));
        }
        let price = match self.basis {
            Basis::Last => q.row.1,
            Basis::Bid => q.row.2[0].0,
            Basis::Ask => q.row.3[0].0,
        };
        if !model::aligned(price, self.tick) {
            return Err(Error::unavailable("价格不符合最小变价单位"));
        }
        Ok(price)
    }
}
#[derive(Default)]
struct Recovery {
    failed: BTreeMap<String, String>,
    rules: HashMap<String, ExitRules>,
}

#[derive(Default)]
struct Worker {
    generation: Option<u64>,
    symbols: Vec<String>,
    waiting: HashMap<String, Waiting>,
    next_sample: i64,
    next_repair: i64,
    repaired: Option<Recovery>,
    dirty: bool,
}

impl Account {
    pub(super) fn conditional_wait(&self, id: &str, reason: Option<String>) {
        let mut b = self.conditional.book.lock().unwrap();
        if b.waits.get(id) != reason.as_ref() {
            if let Some(reason) = reason {
                b.waits.insert(id.into(), reason);
            } else {
                b.waits.remove(id);
            }
            b.changed(self);
        }
    }
    fn conditional_status(&self, state: &str, reason: &str) {
        let mut b = self.conditional.book.lock().unwrap();
        if b.status != state || b.reason != reason {
            b.status = state.into();
            b.reason = reason.into();
            b.changed(self);
        }
    }
    fn restore_protection(
        &self,
        broker: &Broker,
        generation: u64,
        initial: bool,
    ) -> Result<Recovery> {
        let mut result = Recovery::default();
        let mut orders = BTreeMap::<String, BTreeSet<String>>::new();
        {
            let mut b = self.conditional.book.lock().unwrap();
            if initial {
                b.begin_recovery();
                self.residents
                    .invalidate_decisions(|s| b.recovering.contains_key(s), None);
            }
            for g in b.groups.values().filter(|g| {
                !g.imported && g.bound_key == self.key && b.recovering.contains_key(&g.symbol)
            }) {
                if b.sending.contains(&g.id) {
                    result
                        .failed
                        .insert(g.symbol.clone(), "等待主单回执".to_owned());
                }
                orders
                    .entry(g.symbol.clone())
                    .or_default()
                    .extend(g.live_ids());
            }
        }
        if orders.is_empty() {
            return Ok(result);
        }
        if initial {
            self.conditional_status("recovering", "");
        }
        self.risk.scoped(self, "order_query", || {
            if initial {
                broker.refresh_orders(None, None)?;
            }
            for (symbol, id) in self.ledger.lock().order_gaps() {
                if let Some(ids) = orders.get_mut(symbol) {
                    ids.insert(id.clone());
                }
            }
            for (symbol, ids) in &orders {
                if result.failed.contains_key(symbol) {
                    continue;
                }
                for id in ids {
                    let key = (symbol.clone(), id.clone());
                    if let Err(e) = broker.reconcile_order_and_trades(&key) {
                        if e.interrupts_execution()
                            || e.details["error_scope"] == "account_connection"
                        {
                            return Err(e);
                        }
                        result
                            .failed
                            .insert(symbol.clone(), format!("等待核对委托 {id} · {}", e.message));
                        break;
                    }
                    if self.ledger.lock().order(&key).is_none() {
                        result
                            .failed
                            .insert(symbol.clone(), format!("未找到关联委托 {id}，禁止重发"));
                        break;
                    }
                }
            }
            // 整户资产读取要求所有委托逐笔对齐。单合约有缺口时，沿用其他合约已核清的账本。
            let refresh = {
                let ledger = self.ledger.lock();
                if !ledger.valid() && result.failed.keys().any(|s| ledger.unknown.contains(s)) {
                    return Err(Error::unavailable("发送结果未知，等待柜台确认关联委托"));
                }
                ledger.needs_asset_refresh()
                    || (ledger.settled() && (initial || result.failed.len() < orders.len()))
            };
            if refresh {
                broker.assets(None, false)?;
            }
            Ok(())
        })?;
        for symbol in orders.into_keys() {
            if result.failed.contains_key(&symbol) {
                continue;
            }
            if self.ledger.lock().reconciled_position(&symbol).is_none() {
                result
                    .failed
                    .insert(symbol, "等待持仓、委托和逐笔成交核清".into());
                continue;
            }
            // 旧快照的单笔上限可能包含当时的账户配置。恢复时只取合约规格。
            match self.instrument_exit_rules(&symbol) {
                Ok(lots) => {
                    result.rules.insert(symbol, lots);
                }
                Err(e)
                    if e.interrupts_execution()
                        || e.details["error_scope"] == "account_connection" =>
                {
                    return Err(e)
                }
                Err(e) => {
                    result.failed.insert(symbol, e.message);
                }
            }
        }
        if !self.ready()? || generation != self.generation.load(Ordering::Acquire) {
            return Err(Error::unavailable("核对保护组时账户会话已变化"));
        }
        Ok(result)
    }
    fn repair_protection(
        &self,
        w: &mut Worker,
        broker: &Broker,
        generation: u64,
        execution: Option<&str>,
    ) -> Result<()> {
        let now = self.clock.ms();
        let (recovering, keys, refresh) = {
            let b = self.conditional.book.lock().unwrap();
            let idle = execution.is_none().then(|| self.ledger.lock());
            (
                idle.is_some() && !b.recovering.is_empty(),
                b.pending_checks(&self.key, now, idle.as_deref()),
                idle.as_deref().is_some_and(Resident::needs_asset_refresh),
            )
        };
        if !recovering && !refresh && keys.is_empty() {
            w.next_repair = now + 1000;
            return Ok(());
        }
        // 空闲时独占账户操作槽。执行中只查已知单号，不重置账户资产或接管调仓的收尾。
        let (_slot, _resources) = if let Some(run) = execution {
            let Ok(guard) = self.resources.try_lock() else {
                return Ok(());
            };
            if !self.risk.executing(run) {
                return Ok(());
            }
            (None, Some(guard))
        } else {
            let Ok(slot) = self.reserve() else {
                return Ok(());
            };
            (Some(slot), None)
        };
        self.check_protection_generation(generation)?;
        w.next_repair = now + 1000;
        if recovering || refresh {
            w.waiting.clear();
        }
        if recovering {
            w.repaired = Some(self.restore_protection(broker, generation, false)?);
        }
        if !keys.is_empty() {
            self.risk.scoped(self, Scope::Conditional, || {
                for key in keys {
                    let result = if self.ledger.read(|book| book.missing_trades(&key)) {
                        broker.repair_order_trades(&key, None)
                    } else {
                        broker.reconcile_order_and_trades(&key)
                    };
                    if let Err(e) = result {
                        if e.interrupts_execution()
                            || e.details["error_scope"] == "account_connection"
                        {
                            return Err(e);
                        }
                        // @trace 条件单等待核对委托和逐笔
                        trace!(symbol = key.0, order = key.1, e.message);
                    }
                }
                Ok(())
            })?;
        }
        // 先补齐逐笔，再校准整户资产。等待账户槽期间也可能已有其他路径完成校准。
        if !recovering && refresh && self.ledger.read(Resident::needs_asset_refresh) {
            broker.assets(None, false)?;
        }
        self.conditional.wake.notify_one();
        Ok(())
    }

    pub(super) fn check_protection_generation(&self, generation: u64) -> Result<()> {
        if generation != self.generation.load(Ordering::Acquire) {
            return Err(Error::unavailable("处理保护组时账户会话已变化"));
        }
        Ok(())
    }

    fn protect_cycle(&self, w: &mut Worker) -> Result<()> {
        {
            let writer = self.protection_writer();
            drop(writer.flush_decisions(writer.book())?);
        }
        let generation = self.generation.load(Ordering::Acquire);
        let simulation = self.plugin.manifest["signal"] == true;
        if simulation && self.broker().is_err() {
            self.load_simulation()?;
        }
        let broker = self.broker()?;
        if !(simulation && w.generation != Some(generation)) && !self.ready()? {
            w.generation = None;
            return Err(Error::unavailable("交易连接中断或正在核对"));
        }
        if w.generation != Some(generation) {
            w.waiting.clear();
            if self.execution_frame().execution_id.is_some() {
                return Err(Error::unavailable("当前执行收尾后核对保护组"));
            }
            let _slot = self.reserve()?;
            w.repaired = Some(self.restore_protection(&broker, generation, true)?);
            w.next_repair = self.clock.ms() + 1000;
            w.generation = Some(generation);
            w.symbols.clear();
        }
        let keys = self.conditional.symbols();
        if w.symbols != keys && self.execution_frame().execution_id.is_none() {
            w.waiting.clear();
            let Ok(_slot) = self.reserve() else {
                return Ok(());
            };
            self.refresh_depth()?;
            w.symbols = keys;
        }
        let now = self.clock.ms();
        self.conditional_status("running", "");
        let v = Validation::new(self);
        let healthy = broker.state()?.market_available();
        let mut queue = Vec::new();
        let mut changes = Vec::new();
        // 一轮决策与分配、清仓接管互斥，不能在版本竞争时丢掉已经取出的行情。
        let writer = self.protection_writer();
        let mut b = writer.flush_decisions(writer.book())?;
        let progress = self.execution_frame();
        let clearing = progress.kind == "clear_positions";
        self.check_protection_generation(generation)?;
        // 补查期间仍阻止同合约下单。使用同一把锁回放暂存行情、核对成交和保护数量，再允许重新授权。
        let mut rules = HashMap::new();
        if let Some(mut repaired) = w.repaired.take() {
            repaired.failed.retain(|s, _| b.recovering.contains_key(s));
            if b.recovering != repaired.failed {
                b.recovering = repaired.failed;
                b.changed(self);
                self.residents.refresh();
            }
            rules = repaired.rules;
        }
        b.price_session(generation);
        let ids = b.groups.keys().cloned().collect::<Vec<_>>();
        for id in ids {
            let mut g = b.groups[&id].clone();
            if g.imported {
                continue;
            }
            if b.sending.contains(&id) || b.recovering.contains_key(&g.symbol) {
                continue;
            }
            if let Some(lots) = rules.get(&g.symbol) {
                g.lots = Some(lots.clone());
            }
            let mut prices = b.prices.remove(&id).unwrap_or_default();
            if clearing || !g.clear_id.is_empty() {
                prices.clear();
            }
            g.apply_prices(&self.ledger, &self.key, now, &mut prices);
            if !prices.is_empty() {
                b.prices.insert(id.clone(), prices);
            }
            let live = self.symbol_open(&g.symbol);
            if clearing && g.active() {
                if let Some(run) = progress
                    .execution_id
                    .as_deref()
                    .filter(|run| *run != g.clear_id)
                {
                    g.begin_clear(now, run);
                }
            }
            let mut warning = None;
            let mut latest = None;
            if matches!(live, Ok(true)) {
                if !healthy {
                    warning = Some("行情订阅中断".to_string());
                } else {
                    match broker
                        .host
                        .quotes
                        .last_event(&g.symbol)
                        .map(|q| g.checked_price(&q, &v).map(|price| (q.timestamp, price)))
                    {
                        Some(Ok((stamp, price))) => {
                            if stamp > g.price_since
                                || (stamp == g.price_since && g.parent.is_empty())
                            {
                                latest = Some(price);
                            } else if g.opened > EPS {
                                warning = Some("等待成交后的有效行情".into());
                            }
                        }
                        Some(Err(e)) => warning = Some(e.message),
                        None => warning = Some("等待有效行情".into()),
                    }
                }
            } else if let Err(e) = live {
                warning = Some(e.message)
            }
            // 价格只由入站事件驱动。不能让较晚的到期事件抢走积压行情中的首次命中。
            if !g.awaiting_fills {
                g.evaluate(now, None);
            }
            if let Some(exit) = g.overdue_exit(now) {
                warning = Some(format!(
                    "退出委托 {} 已等待 {} 秒，仍在核对",
                    exit.order_id.as_ref().unwrap_or(&exit.id),
                    (now - exit.created_ms) / 1000
                ));
            }
            g.record_takeover(now, progress.execution_id.as_deref());
            {
                if b.warnings.get(&id) != warning.as_ref() {
                    b.warnings.remove(&id);
                    if let Some(reason) = warning {
                        b.warnings.insert(id.clone(), reason);
                    }
                    b.changed(self);
                }
                if latest != b.latest.get(&id).copied() {
                    w.dirty = true;
                    b.latest.remove(&id);
                    if let Some(price) = latest {
                        b.latest.insert(id.clone(), price);
                    }
                }
                if g.active() && g.clear_id.is_empty() && (g.cancel_due(now) || g.winner.is_some())
                {
                    queue.push((g.entry_done, id));
                }
                if b.groups.get(&g.id) != Some(&g) {
                    changes.push(g);
                }
            }
        }
        if !changes.is_empty() {
            b.unsaved.extend(changes);
            b = writer.flush_decisions(b)?;
        }
        // 先核对本轮全部逐笔，再处理每组撤单，最后才分配退出额度。
        let idle = progress.execution_id.is_none().then_some(broker.as_ref());
        let (updates, allocations) = b.check_coverage(self, now, idle)?;
        if !updates.is_empty() || !allocations.is_empty() {
            b = writer.commit_changes(b, updates, allocations)?;
        }
        drop(b);
        drop(writer);
        // 每轮重新路由。只有仍在等待相同动作的组能续用旧排队位置。
        let mut previous = std::mem::take(&mut w.waiting);
        queue.sort_by_key(|(entry_done, _)| *entry_done);
        for (_, id) in queue {
            if !self.active() {
                break;
            }
            let g = self
                .conditional
                .book
                .lock()
                .unwrap()
                .groups
                .get(&id)
                .cloned();
            let Some(g) = g else { continue };
            if !g.can_dispatch(now) {
                continue;
            }
            let mut attempt = Attempt {
                previous: previous.remove(&id),
                waiting: None,
                wake: &self.conditional.wake,
            };
            if let Err(e) = self.dispatch_protection(&broker, generation, &g, &mut attempt) {
                // 尚未取得发送意图的临时错误可重新检查。已取得意图由账本核对，不重发。
                self.conditional_wait(&id, Some(e.message));
            }
            if let Some(entry) = attempt.waiting {
                w.waiting.insert(id, entry);
            }
        }
        drop(previous);
        // 先处理已核清合约的触发和退出，再用同一业务时钟补查尚未确认的订单。
        if now >= w.next_repair && !clearing {
            self.repair_protection(w, &broker, generation, progress.execution_id.as_deref())?;
        }
        if w.dirty && now >= w.next_sample {
            self.notify(Topic::ConditionalDetail);
            w.dirty = false;
            w.next_sample = now + 250;
        }
        Ok(())
    }
    pub(in crate::runtime) async fn conditional_worker(self: Arc<Self>) {
        let mut w = Worker {
            generation: self
                .conditional
                .symbols()
                .is_empty()
                .then(|| self.generation.load(Ordering::Acquire)),
            ..Default::default()
        };
        while self.active() {
            if !self.conditional.has_active() && w.symbols.is_empty() {
                self.conditional.wake.notified().await;
                // 空账本唤醒后的第一组属于当前连接，不能等到执行结束才开始保护。
                w.generation = Some(self.generation.load(Ordering::Acquire));
                continue;
            }
            let result = self
                .blocking(move |a| {
                    let result = a.protect_cycle(&mut w);
                    Ok((w, result))
                })
                .await;
            let Ok((worker, status)) = result else {
                self.stop(false);
                break;
            };
            w = worker;
            if status.is_err() || !self.conditional.has_active() {
                w.waiting.clear();
            }
            if !self.active() {
                break;
            }
            if !self.conditional.has_active() {
                if w.symbols.is_empty() || self.execution_frame().execution_id.is_some() {
                    w.symbols.clear();
                } else if status.is_err() {
                    // 失去连接时无需为已结束的保护组重建会话。
                    w.symbols.clear();
                } else {
                    tokio::select! {
                        _=self.conditional.wake.notified()=>(),
                        _=self.clock.wait_until(self.clock.time_us()+250_000)=>(),
                    }
                }
                continue;
            }
            if let Err(e) = status {
                w.generation = None;
                self.conditional_status("degraded", &e.message);
                // 恢复查询本身会发布活动事件。失败时不能被自己的通知唤醒反复抢占账户。
                let retry = self.clock.time_us() + 1_000_000;
                while self.active() && self.clock.time_us() < retry && self.conditional.has_active()
                {
                    tokio::select! {
                        _=self.conditional.wake.notified()=>(),
                        _=self.clock.wait_until(retry)=>break,
                    }
                }
            } else {
                tokio::select! {
                  _=self.conditional.wake.notified()=>(),
                  _=self.clock.wait_until(self.clock.time_us()+250_000),if self.conditional.active.load(Ordering::Acquire)=>(),
                }
            }
        }
    }
}
