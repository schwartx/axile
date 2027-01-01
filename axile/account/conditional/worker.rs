use super::*;
use crate::runtime::price::validation::Validation;
use axile_accounting::resident::Key;
use std::collections::BTreeSet;

// 到达时判断该帧是否有效，成交时间决定它适用的保护数量。委托价格仍在发送前重新查询。
pub(super) struct Observation {
    at: i64,
    stamp: i64,
    price: f64,
}

const PRICE_LIMIT: usize = 8192;

impl Book {
    pub(super) fn busy(&self, g: &Group) -> bool {
        self.running.contains_key(&g.id)
            || g.entry_done && self.running.values().any(|s| *s == g.symbol)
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
                    self.waits.get(&g.id).is_some_and(|(until, _)| *until <= at) && !self.busy(g);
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
            revoke |= next.lock_decision(at, &mut self.unsaved);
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
        if next.lock_decision(now, &mut self.unsaved) {
            a.residents
                .invalidate_contract(&g.symbol, a.clock.time_us());
            a.conditional.wake.notify_one();
        }
    }
}

impl Group {
    fn lock_decision(self, at: i64, pending: &mut Vec<Group>) -> bool {
        if !self.blocks_orders(at) {
            return false;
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
        self.reconcile(&account.ledger.lock(), now, &mut prices);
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
        exit: Option<&mut model::Share>,
        prices: &mut VecDeque<Observation>,
    ) -> bool {
        let key = (self.symbol.clone(), id.to_owned());
        let opening = exit.is_none();
        let side = axile_accounting::engine::OrderSide::from_order(opening == self.long, !opening);
        let credited = self
            .fills
            .iter()
            .filter(|f| f.order_id == id && f.opening == opening);
        let (owner, qty) = match exit.as_ref() {
            None => (self.execution.clone(), self.entry_limit),
            Some(s) => (
                format!("exit:{}", self.id),
                s.quantity + credited.clone().map(|f| f.quantity).sum::<f64>(),
            ),
        };
        let mut settlement = match book.confirmed_order(
            &key,
            &owner,
            side,
            qty,
            credited.map(|f| (f.trade_id.as_str(), f.quantity, f.price)),
        ) {
            Ok(Some(report)) => report,
            Ok(None) => {
                self.awaiting_fills = true;
                return false;
            }
            Err(e) => {
                self.block(now, Error::from(e).message);
                return false;
            }
        };
        if opening && !prices.is_empty() {
            settlement
                .fills
                .sort_by_key(|(_, (_, time, ..))| model::fill_ms(time));
        }
        let before = self.closed;
        for (trade_id, (order, time, quantity, price, _)) in settlement.fills {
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
        if let Some(share) = exit {
            if share.offset == "close_today" && self.closed > before {
                let Ok(day) = crate::runtime::schedule::trading_day(crate::runtime::clock::local(
                    share.created_ms * 1000,
                )) else {
                    self.block(now, "平今成交交易日未核清");
                    return false;
                };
                self.reduce_today(day, self.closed - before);
            }
            share.quantity = settlement.outstanding.unwrap_or_default();
        }
        if !opening && settlement.failed && self.remaining() > EPS {
            let reason = format!("退出委托 {id} 未全部成交，剩余 {} 待核对", self.remaining());
            self.log(now, &reason);
            self.exit_issue = Some(reason);
        }
        settlement.outstanding.is_none()
    }
    pub(super) fn reconcile(
        &mut self,
        book: &Resident,
        now: i64,
        prices: &mut VecDeque<Observation>,
    ) {
        self.awaiting_fills = false;
        if let Some(id) = &self.uncertain_cancel {
            let key = (self.symbol.clone(), id.clone());
            if book.account.order_ready(&key) {
                self.log(now, format!("已确认撤单终态 {id}"));
                self.uncertain_cancel = None;
            }
        }
        if !self.entry_done {
            if self.parent.is_empty() {
                self.block(now, "主单回执未知，禁止重发");
                return;
            }
            if self.collect(book, now, &self.parent.clone(), None, prices) {
                self.entry_terminal(now)
            }
        }
        for (id, mut share) in std::mem::take(&mut self.reserved) {
            if !self.collect(book, now, &id, Some(&mut share), prices) {
                self.reserved.insert(id, share);
            }
        }
        if let Some(i) = self
            .winner
            .filter(|_| self.closed > EPS && self.reason.is_empty())
        {
            self.orders[i].state = State::Partial;
        }
        if self.winner.is_some() && self.remaining() <= EPS && self.clear_id.is_empty() {
            self.finish(now, State::Invalidated, "保护数量已平仓")
        }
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
// 一次扫描汇总每个受保护合约。只在恢复期间要求重新核验合约规格。
type Protected = HashMap<String, Option<f64>>;

impl Account {
    fn conditional_status(&self, state: &str, reason: &str) {
        let mut b = self.conditional.book.lock().unwrap();
        if b.status != state || b.reason != reason {
            b.status = state.into();
            b.reason = reason.into();
            b.changed(self);
        }
    }
    // 只贡献保护组知道的关联单号。委托缺口、查询额度和资产校准由账户统一处理。
    pub(in crate::runtime) fn protection_keys(&self, keys: &mut BTreeSet<Key>) -> Protected {
        let mut b = self.conditional.book.lock().unwrap();
        let mut symbols = Protected::new();
        if b.status == "running" {
            let Book {
                groups,
                recovering,
                running,
                sending,
                ..
            } = &mut *b;
            for g in groups.values() {
                let restore = recovering.get(&g.symbol).is_some_and(|s| s.is_err());
                let tick = symbols
                    .entry(g.symbol.clone())
                    .or_insert(restore.then_some(g.tick));
                // 若同一合约还在交接或有归属冲突，整组合约继续阻断。
                if g.bound_key != self.key || tick.is_some_and(|t| (t - g.tick).abs() > EPS) {
                    recovering.insert(g.symbol.clone(), Err("保护组账户或最小价位不一致".into()));
                    *tick = None;
                    continue;
                }
                if sending.contains(&g.id) {
                    *tick = None;
                    continue;
                }
                if !restore && running.contains_key(&g.id) {
                    continue;
                }
                // Driver 结束后的在途委托和撤单都由账户继续核对。
                let parent =
                    (!g.entry_done && !g.parent.is_empty() && (restore || g.awaiting_fills))
                        .then_some(&g.parent);
                for id in parent
                    .into_iter()
                    .chain(g.reserved.keys())
                    .chain(&g.uncertain_cancel)
                {
                    keys.insert((g.symbol.clone(), id.clone()));
                }
            }
        }
        symbols
    }

    pub(in crate::runtime) fn resume_protection(
        &self,
        symbols: Protected,
        mut failed: BTreeMap<String, String>,
        generation: u64,
    ) -> Result<()> {
        self.check_protection_generation(generation)?;
        for (symbol, tick) in symbols {
            let Some(tick) = tick else { continue };
            let result = if let Some(reason) = failed.remove(&symbol) {
                Err(reason)
            } else if self.ledger.lock().reconciled_position(&symbol).is_none() {
                Err("等待持仓、委托和逐笔成交核清".into())
            } else {
                match self.instrument_exit_rules(&symbol, Some(tick)) {
                    Ok((_, r)) => Ok((r.trade_n, r.split)),
                    Err(e) if e.interrupts_recovery() => return Err(e),
                    Err(e) => Err(e.message),
                }
            };
            let mut b = self.conditional.book.lock().unwrap();
            self.check_protection_generation(generation)?;
            if let Some(old) = b.recovering.get_mut(&symbol).filter(|v| **v != result) {
                *old = result;
                b.changed(self);
                self.conditional.wake.notify_one();
            }
        }
        Ok(())
    }

    pub(in crate::runtime) fn check_protection_generation(&self, generation: u64) -> Result<()> {
        if generation != self.generation.load(Ordering::Acquire) {
            return Err(Error::unavailable("处理保护组时账户会话已变化"));
        }
        Ok(())
    }

    fn protect_cycle(&self, previous: Option<u64>) -> Result<Option<i64>> {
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
        let reconnect = previous != Some(generation);
        if !(simulation && reconnect) && !self.ready()? {
            return Err(Error::unavailable("交易连接中断或正在核对"));
        }
        if reconnect {
            if self.execution_frame().execution_id.is_some() {
                return Err(Error::unavailable("当前执行收尾后核对保护组"));
            }
            let mut b = self.conditional.book.lock().unwrap();
            b.begin_recovery();
            for s in b.recovering.keys() {
                self.residents.invalidate_contract(s, self.clock.time_us());
            }
        }
        let now = self.clock.ms();
        self.conditional_status("running", "");
        if reconnect {
            self.residents.refresh();
        }
        // 一轮决策与分配、清仓接管互斥，不能在版本竞争时丢掉已经取出的行情。
        let writer = self.protection_writer();
        let mut b = writer.flush_decisions(writer.book())?;
        let progress = self.execution_frame();
        let clearing = progress.kind == "clear_positions";
        self.check_protection_generation(generation)?;
        // 清仓受理先于交接落库。等待执行入口唤醒，保留尚未消费的回报游标和恢复结果。
        if clearing
            && b.groups
                .values()
                .any(|g| Some(&g.clear_id) != progress.execution_id.as_ref())
        {
            return Ok(None);
        }
        // 补查期间仍阻止同合约下单。使用同一把锁回放暂存行情、核对成交和保护数量，再允许重新授权。
        b.price_session(generation);
        let cursor = self.ledger.read(Resident::change_cursor);
        let changed = b.observed != Some(cursor);
        b.observed = Some(cursor);
        let Book {
            groups,
            prices,
            sending,
            recovering,
            unsaved,
            ..
        } = &mut *b;
        for (id, prior) in groups.iter() {
            let restored = match recovering.get(&prior.symbol) {
                Some(Err(_)) => continue,
                Some(Ok(rules)) => Some(*rules),
                None => None,
            };
            if sending.contains(id) {
                continue;
            }
            if !prices.contains_key(id)
                && restored.is_none()
                && prior.bound_key == self.key
                && !(changed && !prior.settled())
                && prior.deadline().is_none_or(|t| t > now)
            {
                continue;
            }
            let mut g = prior.clone();
            if let Some((trade_n, split)) = restored {
                (g.trade_n, g.split) = (trade_n, split);
            }
            let samples = prices
                .remove(id)
                .filter(|_| g.clear_id.is_empty())
                .unwrap_or_default();
            g.apply_prices(self, now, samples, prices);
            // 不能让较晚的到期事件抢走积压行情中的首次命中。
            if !g.awaiting_fills {
                g.evaluate(now, None);
            }
            if &g != prior {
                unsaved.push(g);
            }
        }
        let resumed = recovering.values().any(|state| state.is_ok());
        recovering.retain(|_, v| v.is_err());
        if resumed {
            b.changed(self);
            self.residents.refresh();
        }
        b = writer.flush_decisions(b)?;
        if clearing {
            return Ok(None); // 清仓结束由 execution_changed 唤醒。
        }
        let updates = b.check_coverage(self, now, &broker)?;
        b = writer.commit_changes(b, updates, Allocations::new())?;
        // 行情、账户回报和执行完成均会唤醒。定时只等待条件到点或失败重试。
        let mut queue = vec![];
        let mut next = i64::MAX;
        for g in b
            .groups
            .values()
            .filter(|g| !b.sending.contains(&g.id) && !b.recovering.contains_key(&g.symbol))
        {
            if let Some(at) = g.deadline().filter(|t| *t > now) {
                next = next.min(at);
            }
            if !g.needs_action(now) || b.busy(g) {
                continue;
            }
            match b.waits.get(&g.id) {
                Some((until, _)) if *until > now => next = next.min(*until),
                _ => queue.push(g.clone()),
            }
        }
        drop(b);
        drop(writer);
        queue.sort_by_key(|g| g.entry_done);
        for g in queue {
            if !self.active() {
                break;
            }
            let id = g.id.clone();
            if let Err(e) = self.dispatch_protection(&broker, generation, g) {
                next = next.min(now + RETRY_MS);
                let mut book = self.conditional.book.lock().unwrap();
                if book
                    .waits
                    .get(&id)
                    .is_none_or(|(_, reason)| *reason != e.message)
                {
                    book.waits.insert(id, (0, e.message));
                    book.changed(self);
                }
            }
        }
        if changed {
            self.residents.refresh();
        }
        Ok((next != i64::MAX).then_some(next))
    }
    pub(in crate::runtime) async fn conditional_worker(self: Arc<Self>) {
        let mut previous = None;
        while self.active() {
            if !self.conditional.has_active() {
                self.conditional.wake.notified().await;
                // 空账本唤醒后的第一组属于当前连接，不能等到执行结束才开始保护。
                previous = Some(self.generation.load(Ordering::Acquire));
                continue;
            }
            let generation = self.generation.load(Ordering::Acquire);
            let status = self.blocking(move |a| a.protect_cycle(previous)).await;
            previous = status.is_ok().then_some(generation);
            if !self.active() {
                break;
            }
            if !self.conditional.has_active() {
                continue;
            }
            match status {
                Ok(None) => self.conditional.wake.notified().await,
                Ok(Some(deadline)) => tokio::select! {
                    _ = self.conditional.wake.notified() => (),
                    _ = self.clock.wait_until(deadline.saturating_mul(1000)) => (),
                },
                Err(e) => {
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
        self.risk.interrupt();
        while !self.conditional.book.lock().unwrap().running.is_empty() {
            self.conditional.wake.notified().await;
        }
    }
}
