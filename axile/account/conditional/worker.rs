use super::*;
use crate::runtime::quota::charge::{Attempt, Waiting};
use crate::runtime::quota::session::Scope;
use crate::runtime::{broker::Broker, price::validation::Validation};
use axile_accounting::activity;
use std::{collections::BTreeSet, sync::Arc};

// 到达时判断该帧是否有效，成交时间决定它适用的保护数量。委托价格仍在发送前重新查询。
pub(super) struct Observation {
    at: i64,
    stamp: i64,
    price: f64,
}

const PRICE_LIMIT: usize = 8192;
const EXIT_CHECK_MS: i64 = 30_000;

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
                keys.extend(g.live_keys());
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
            self.observed = None;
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
        let mut wake = false;
        for g in self
            .groups
            .values()
            .filter(|g| &g.symbol == symbol && g.can_monitor())
        {
            if g.winner.is_some() {
                wake |=
                    self.waits.contains_key(&g.id) && g.dispatch_at(at).is_some_and(|t| t <= at);
                continue;
            }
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
                    wake |= prices.is_empty() || prices.len() == PRICE_LIMIT;
                    prices.push_back(sample);
                }
                continue;
            }
            // 与发送登记共用保护锁。只在内存中锁定触发，柜台回调不写数据库、不报撤单。
            let next =
                if g.entry_done || self.observed == Some(a.ledger.read(Resident::change_cursor)) {
                    let Some(next) = g.decision(at, Some((sample.stamp, sample.price))) else {
                        continue;
                    };
                    next
                } else {
                    // 同批新成交可能改变止损线，沿用回放时的逐笔边界。
                    wake = true;
                    let mut next = g.clone();
                    next.apply_prices(a, at, VecDeque::from([sample]), &mut self.prices);
                    next
                };
            revoke |= next.lock_decision(a, at, &mut self.unsaved);
        }
        if revoke {
            a.residents.invalidate_contract(symbol, a.clock.time_us());
        }
        if revoke || wake {
            a.conditional.wake.notify_one();
        }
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
        let Some(prices) = self.prices.remove(&g.id).filter(|q| !q.is_empty()) else {
            return;
        };
        let mut next = g.clone();
        next.apply_prices(a, now, prices, &mut self.prices);
        if next.lock_decision(a, now, &mut self.unsaved) {
            a.residents
                .invalidate_contract(&g.symbol, a.clock.time_us());
            a.conditional.wake.notify_one();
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
        account: &Account,
        now: i64,
        mut prices: VecDeque<Observation>,
        pending: &mut HashMap<String, VecDeque<Observation>>,
    ) {
        if self.bound_key != account.key {
            self.block(now, "账户连接配置已变更，请核对保护归属");
            return;
        }
        if prices.len() > PRICE_LIMIT {
            prices.clear();
            self.block(now, "本组行情积压超限，需重新核对触发条件");
        }
        self.reconcile_with_prices(&account.ledger.lock(), now, &mut prices);
        // 主单逐笔不齐时还不能确定每一帧对应的保护数量和触发价。
        if self.awaiting_fills && !self.entry_done {
            if !prices.is_empty() {
                pending.insert(self.id.clone(), prices);
            }
            return;
        }
        for p in prices {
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
        let missing = book.missing_trades(&key);
        if opening && missing {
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
        // 账本已按委托关联和去重。重启后只需与本单已入组的审计逐笔比对。
        let mut saved: HashMap<_, _> = self
            .fills
            .iter()
            .filter(|f| f.order_id == id)
            .map(|f| (f.trade_id.clone(), (f.opening, f.quantity, f.price)))
            .collect();
        for ((_, day, exchange, trade), (order, time, quantity, price, _), info) in trades {
            if order != id
                || info.weak_identity
                || (!info.direction.is_empty() && info.direction != expected)
                || trade.trim().is_empty()
            {
                self.block(now, "成交归属或方向未核清");
                return false;
            }
            let trade_id = format!("{day}/{exchange}/{trade}");
            if let Some(prior) = saved.remove(&trade_id) {
                if prior != (opening, quantity, price) {
                    self.block(now, "同一成交回报内容冲突");
                    return false;
                }
                continue;
            }
            // 同批中较早的行情属于上一次成交均价，先判定它，再重算阈值。
            if opening && !prices.is_empty() {
                let boundary = model::fill_ms(&time).unwrap_or(now);
                while prices.front().is_some_and(|p| p.stamp < boundary) {
                    let p = prices.pop_front().unwrap();
                    self.evaluate(p.at, Some((p.stamp, p.price)));
                }
            }
            let fill = pb::ConditionalFill {
                order_id: order,
                trade_id,
                quantity,
                price,
                opening,
                time,
            };
            if !self.fill(now, fill) {
                return false;
            }
        }
        let Some(row) = book.session.present(&key) else {
            return false;
        };
        let status = row.status();
        if !row.terminal() {
            // 预登记编号本身不是柜台回执。
            if self.unknown_send
                && row.info.direction == expected
                && matches!(status, activity::PENDING | activity::PARTIALLY_FILLED)
            {
                self.unknown_send = false;
                self.log(now, format!("已核实在途委托 {id}"));
            }
            return false;
        }
        if missing {
            self.awaiting_fills = true;
            return false;
        }
        if row.info.direction != expected || !row.aligned() || !saved.is_empty() {
            self.block(now, "委托终态与逐笔成交尚未核清");
            return false;
        }
        self.unknown_send = false;
        // 整户清仓撤掉在途退出后，余量由清仓交接统一核定。拒单仍需单独核查。
        let recalled = !self.clear_id.is_empty() && status == activity::CANCELED;
        if !opening && status != activity::FILLED && !recalled && self.remaining() > EPS {
            let reason = format!("退出委托 {id} 未全部成交，剩余 {} 待核对", self.remaining());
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
        let terminal = |key: &_| book.session.present(key).is_some_and(|r| r.terminal());
        self.cancel_backoff
            .take_if(|(id, _)| terminal(&(self.symbol.clone(), id.clone())));
        if let Some(id) = &self.uncertain_cancel {
            let key = (self.symbol.clone(), id.clone());
            if book.missing_trades(&key) {
                self.awaiting_fills = true;
            } else if terminal(&key) {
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
                self.entry_terminal(now)
            }
        }
        if let Some(intent) = self.exits.last().filter(|x| !x.terminal) {
            let Some(id) = intent.order_id.clone() else {
                self.block(now, "退出委托回执未知，禁止重发");
                return;
            };
            if self.collect(book, now, &id, false, prices) {
                self.pending = 0.;
                self.exits.last_mut().unwrap().terminal = true
            }
            if self.closed > EPS && self.reason.is_empty() {
                if let Some(i) = self.winner {
                    self.orders[i].state = State::Partial
                }
            }
        }
        if self.winner.is_some() && self.remaining() <= EPS && self.clear_id.is_empty() {
            self.finish(now, State::Invalidated, "保护数量已平仓")
        }
    }
    pub(super) fn overdue_exit(&self, now: i64) -> Option<&model::Intent> {
        self.exits
            .last()
            .filter(|e| !e.terminal && now - e.created_ms >= EXIT_CHECK_MS)
    }
    fn live_keys(&self) -> impl Iterator<Item = axile_accounting::resident::Key> + '_ {
        (!self.entry_done && !self.parent.is_empty())
            .then_some(&self.parent)
            .into_iter()
            .chain(
                self.exits
                    .iter()
                    .filter(|e| !e.terminal)
                    .filter_map(|e| e.order_id.as_ref()),
            )
            .chain(&self.uncertain_cancel)
            .chain(self.cancel_backoff.as_ref().map(|(id, _)| id))
            .map(|id| (self.symbol.clone(), id.clone()))
    }
    pub(super) fn checked_price(&self, q: &PriceData, v: &Validation) -> Result<f64> {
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
    waiting: HashMap<String, Waiting>,
    next_repair: i64,
    repaired: Option<Recovery>,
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
        let mut symbols = BTreeMap::new();
        let mut orders = BTreeSet::new();
        {
            let mut b = self.conditional.book.lock().unwrap();
            if initial {
                b.begin_recovery();
                for symbol in b.recovering.keys() {
                    self.residents
                        .invalidate_contract(symbol, self.clock.time_us());
                }
            }
            for g in b
                .groups
                .values()
                .filter(|g| g.bound_key == self.key && b.recovering.contains_key(&g.symbol))
            {
                if b.sending.contains(&g.id) {
                    result
                        .failed
                        .insert(g.symbol.clone(), "等待主单回执".to_owned());
                }
                let tick = symbols.entry(g.symbol.clone()).or_insert(g.tick);
                if (*tick - g.tick).abs() > EPS {
                    result
                        .failed
                        .insert(g.symbol.clone(), "同合约保护组最小价位不一致".into());
                }
                orders.extend(g.live_keys());
            }
        }
        if symbols.is_empty() {
            return Ok(result);
        }
        if initial {
            self.conditional_status("recovering", "");
        }
        self.risk.scoped(self, "order_query", || {
            if initial {
                broker.refresh_orders(None, None)?;
            }
            orders.extend(
                self.ledger
                    .lock()
                    .order_gaps()
                    .filter(|key| symbols.contains_key(&key.0))
                    .cloned(),
            );
            orders.retain(|key| !result.failed.contains_key(&key.0));
            result.failed.extend(broker.reconcile_orders(self, orders)?);
            // 先认领已核清的退出委托，资产校准才能正确保留其冻结量。
            for symbol in symbols.keys() {
                if !result.failed.contains_key(symbol) {
                    let groups = self.conditional.book.lock().unwrap();
                    if let Err(e) =
                        groups.claim_exits(&self.key, &mut self.ledger.lock(), Some(symbol))
                    {
                        result.failed.insert(symbol.clone(), e.message);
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
                    || (ledger.settled() && (initial || result.failed.len() < symbols.len()))
            };
            if refresh {
                broker.assets(None, false)?;
            }
            Ok(())
        })?;
        for (symbol, tick) in symbols {
            if result.failed.contains_key(&symbol) {
                continue;
            }
            if self.ledger.lock().reconciled_position(&symbol).is_none() {
                result
                    .failed
                    .insert(symbol, "等待持仓、委托和逐笔成交核清".into());
                continue;
            }
            match self.instrument_exit_rules(&symbol, Some(tick)) {
                Ok((_, lots)) => {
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
            w.next_repair = 0;
            return Ok(());
        }
        // 取不到操作槽时也要留一次重试，不依赖浏览器、行情或下一轮调仓。
        w.next_repair = now + 1000;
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
        if recovering || refresh {
            w.waiting.clear();
        }
        if recovering {
            w.repaired = Some(self.restore_protection(broker, generation, false)?);
        }
        if !keys.is_empty() {
            self.risk.scoped(self, Scope::Conditional, || {
                broker.reconcile_orders(self, keys)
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

    fn protect_cycle(&self, w: &mut Worker) -> Result<Option<i64>> {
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
            // 恢复的保护组没有新增事件。会话就绪后由账户补齐共享订阅。
            self.residents.refresh();
        }
        let now = self.clock.ms();
        self.conditional_status("running", "");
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
        let cursor = self.ledger.read(Resident::change_cursor);
        let changed = b.observed != Some(cursor);
        // 回执移交会重置游标，恢复成功则通过 rules 强制核对该合约。
        b.observed = Some(cursor);
        let run = progress.execution_id.as_deref();
        let Book {
            groups,
            prices,
            sending,
            recovering,
            unsaved,
            ..
        } = &mut *b;
        for (id, prior) in groups.iter() {
            if sending.contains(id) || recovering.contains_key(&prior.symbol) {
                continue;
            }
            let clear = run.filter(|r| clearing && *r != prior.clear_id);
            let takeover = run.is_some_and(|r| prior.taken() && !prior.takeovers.contains(r));
            if clear.is_none()
                && !takeover
                && !prices.contains_key(id)
                && !rules.contains_key(&prior.symbol)
                && prior.bound_key == self.key
                && !(changed && !prior.settled())
                && prior.deadline().is_none_or(|t| t > now)
            {
                continue;
            }
            let mut g = prior.clone();
            if let Some(lots) = rules.get(&g.symbol) {
                g.lots = lots.clone();
            }
            let samples = prices
                .remove(id)
                .filter(|_| !clearing && g.clear_id.is_empty())
                .unwrap_or_default();
            g.apply_prices(self, now, samples, prices);
            if let Some(run) = clear.filter(|_| g.active()) {
                g.begin_clear(now, run);
            }
            // 不能让较晚的到期事件抢走积压行情中的首次命中。
            if !g.awaiting_fills {
                g.evaluate(now, None);
            }
            g.record_takeover(now, run);
            if &g != prior {
                unsaved.push(g);
            }
        }
        b = writer.flush_decisions(b)?;
        // 先核对本轮全部逐笔，再处理每组撤单，最后才分配退出额度。
        let idle = progress.execution_id.is_none().then_some(broker.as_ref());
        let (updates, allocations) = b.check_coverage(self, now, idle)?;
        if !updates.is_empty() || !allocations.is_empty() {
            b = writer.commit_changes(b, updates, allocations)?;
        }
        let mut queue = b
            .groups
            .values()
            .filter(|g| {
                !b.sending.contains(&g.id)
                    && !b.recovering.contains_key(&g.symbol)
                    && g.dispatch_at(now).is_some_and(|t| t <= now)
            })
            .cloned()
            .collect::<Vec<_>>();
        drop(b);
        drop(writer);
        // 每轮重新路由。只有仍在等待相同动作的组能续用旧排队位置。
        let mut previous = std::mem::take(&mut w.waiting);
        queue.sort_by_key(|g| g.entry_done);
        for g in queue {
            if !self.active() {
                break;
            }
            let mut attempt = Attempt {
                previous: previous.remove(&g.id),
                waiting: None,
                wake: &self.conditional.wake,
            };
            if let Err(e) = self.dispatch_protection(&broker, generation, &g, &mut attempt) {
                // 尚未取得发送意图的临时错误可重新检查。已取得意图由账本核对，不重发。
                self.conditional_wait(&g.id, Some(e.message));
            }
            if let Some(entry) = attempt.waiting {
                w.waiting.insert(g.id, entry);
            }
        }
        drop(previous);
        // 先处理已核清合约的触发和退出，再用同一业务时钟补查尚未确认的订单。
        if now >= w.next_repair && !clearing {
            self.repair_protection(w, &broker, generation, progress.execution_id.as_deref())?;
        }
        // 正常监控只等事件与真实到期时间。在途退出到达补查期限后才需再看账本。
        let book = self.conditional.book.lock().unwrap();
        let mut next = (w.next_repair > 0 && !clearing).then_some(w.next_repair);
        for g in book.groups.values() {
            // 回执移交、清仓交接与恢复完成均有账户事件。
            if clearing || book.sending.contains(&g.id) || book.recovering.contains_key(&g.symbol) {
                continue;
            }
            // 在途满 30 秒后改由补查安排下一次核对。
            let check = g
                .exits
                .last()
                .filter(|e| !e.terminal)
                .map(|e| e.created_ms + EXIT_CHECK_MS);
            next = next
                .into_iter()
                .chain(g.deadline().into_iter().chain(check).filter(|t| *t > now))
                .chain(g.dispatch_at(now).map(|t| t.max(now + 250)))
                .min();
        }
        Ok(next)
    }
    pub(in crate::runtime) async fn conditional_worker(self: Arc<Self>) {
        let mut w = Worker {
            generation: (!self.conditional.has_active())
                .then(|| self.generation.load(Ordering::Acquire)),
            ..Default::default()
        };
        while self.active() {
            if !self.conditional.has_active() {
                self.conditional.wake.notified().await;
                // 空账本唤醒后的第一组属于当前连接，不能等到执行结束才开始保护。
                w.generation = Some(self.generation.load(Ordering::Acquire));
                w.next_repair = 0;
                w.repaired = None;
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
            if !self.active() {
                break;
            }
            if !self.conditional.has_active() {
                w.waiting.clear();
                continue;
            }
            match status {
                Ok(None) => self.conditional.wake.notified().await,
                Ok(Some(deadline)) => tokio::select! {
                    _ = self.conditional.wake.notified() => (),
                    _ = self.clock.wait_until(deadline.saturating_mul(1000)) => (),
                },
                Err(e) => {
                    w.waiting.clear();
                    w.generation = None;
                    self.conditional_status("degraded", &e.message);
                    // 恢复查询本身会发布活动事件。失败时不能被自己的通知唤醒反复抢占账户。
                    let retry = self.clock.time_us() + 1_000_000;
                    while self.active()
                        && self.clock.time_us() < retry
                        && self.conditional.has_active()
                    {
                        tokio::select! {
                            _=self.conditional.wake.notified()=>(),
                            _=self.clock.wait_until(retry)=>break,
                        }
                    }
                }
            }
        }
    }
}
