use super::*;
use crate::runtime::price::validation::Validation;
use crate::runtime::AccountEvent;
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
        let mut wake = false;
        for g in self
            .groups
            .values()
            .filter(|g| &g.symbol == symbol && g.can_monitor())
        {
            if g.rules.intent.is_some() {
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
            // 还不能确认保护数量时按组积压，等待本组回报核清。
            if self.sending.contains(&g.id)
                || self.recovering.contains_key(symbol)
                || self.unsaved.iter().any(|row| row.id == g.id)
                || g.blocked()
                || g.uncertain_cancel.is_some()
                || self.prices.contains_key(&g.id)
            {
                let prices = self.prices.entry(g.id.clone()).or_default();
                if prices.len() <= PRICE_LIMIT {
                    wake |= prices.is_empty() || prices.len() == PRICE_LIMIT;
                    prices.push_back(sample);
                }
                continue;
            }
            // 正常行情只在命中时复制。新成交和积压行情由同一个入口按逐笔边界推进。
            let next =
                if g.entry_done || self.observed == Some(a.ledger.read(Resident::change_cursor)) {
                    g.decision(at, Some((sample.stamp, sample.price)))
                } else {
                    self.prices.insert(g.id.clone(), VecDeque::from([sample]));
                    g.advance(a, &a.ledger.lock(), at, &mut self.prices, None)
                };
            if let Some(next) = next {
                self.unsaved.push(next);
                wake = true;
            }
        }
        if wake {
            a.wake_conditional();
        }
    }
}

impl<'a> Writer<'a> {
    // 保护轮次、份额分配和拆单共用一次核销。写库时释放账本，回来后重新确认版本。
    pub(super) fn current(
        &self,
        mut b: Locked<'a>,
    ) -> Result<(Locked<'a>, MutexGuard<'a, Resident>)> {
        let a = self.account;
        loop {
            b = self.flush_decisions(b)?;
            let ledger = a.ledger.lock();
            let now = a.clock.ms();
            b.price_session(a.generation.load(Ordering::Acquire));
            let cursor = ledger.change_cursor();
            let changed = b.observed != Some(cursor);
            let book = &mut *b;
            for (id, g) in &book.groups {
                if book.sending.contains(id) {
                    continue;
                }
                let rules = match book.recovering.get(&g.symbol) {
                    Some(Err(_)) => continue,
                    Some(Ok(rules)) => Some(*rules),
                    None => None,
                };
                if book.prices.contains_key(id)
                    || rules.is_some()
                    || g.bound_key != a.key
                    || changed && !g.settled()
                    || g.deadline().is_some_and(|t| t <= now)
                {
                    if let Some(next) = g.advance(a, &ledger, now, &mut book.prices, rules) {
                        book.unsaved.push(next);
                    }
                }
            }
            let resumed = b.recovering.values().any(|r| r.is_ok());
            if resumed {
                b.recovering.retain(|_, result| result.is_err());
                b.changed(a);
            }
            b.observed = Some(cursor);
            // 恢复查询本身也会更新资产游标。缺单时由账户的补查时钟重试，
            // 不让同一次查询的快照再次启动查询。
            if resumed
                || changed
                    && b.groups.values().any(|g| {
                        !b.recovering.contains_key(&g.symbol)
                            && !b.busy(g)
                            && (g.awaiting_report() || !g.reserved.is_empty())
                    })
            {
                a.plugins.refresh();
            }
            if b.unsaved.is_empty() {
                return Ok((b, ledger));
            }
            drop(ledger);
            a.wake_conditional();
        }
    }
}

impl Group {
    fn advance(
        &self,
        a: &Account,
        ledger: &Resident,
        now: i64,
        pending: &mut HashMap<String, VecDeque<Observation>>,
        rules: Option<(u8, bool)>,
    ) -> Option<Self> {
        let mut g = self.clone();
        if let Some(rules) = rules {
            (g.trade_n, g.split) = rules;
            g.cursor = None;
            for share in g.reserved.values_mut() {
                share.cursor = None;
            }
        }
        let mut prices = pending
            .remove(&g.id)
            .filter(|_| g.clear_id.is_empty())
            .unwrap_or_default();
        if g.bound_key != a.key {
            g.block(now, "账户连接配置已变更，请核对保护归属");
        } else {
            if prices.len() > PRICE_LIMIT {
                prices.clear();
                g.block(now, "本组行情积压超限，需重新核对触发条件");
            }
            g.reconcile(ledger, now, &mut prices);
            if g.rules.intent.is_some() {
                return (g != *self).then_some(g);
            }
            if g.awaiting_fills && !g.entry_done {
                if !prices.is_empty() {
                    pending.insert(g.id.clone(), prices);
                }
            } else {
                for p in prices {
                    g.evaluate(p.at, Some((p.stamp, p.price)));
                }
                // 已到期的定时条件不能抢走更早的价格命中。
                if !g.awaiting_fills {
                    g.evaluate(now, None);
                }
            }
        }
        (g != *self).then_some(g)
    }

    fn collect(
        &mut self,
        book: &Resident,
        now: i64,
        id: &str,
        mut exit: Option<&mut group::Share>,
        prices: &mut VecDeque<Observation>,
    ) -> bool {
        let key = (self.symbol.clone(), id.to_owned());
        let opening = exit.is_none();
        let side = axile_accounting::engine::OrderSide::from_order(opening == self.long, !opening);
        let credited = self
            .fills
            .iter()
            .filter(|f| f.order_id == id && f.opening == opening);
        let (owner, qty, cursor) = match exit.as_deref_mut() {
            None => (self.execution.clone(), self.entry_limit, &mut self.cursor),
            Some(s) => (format!("exit:{}", self.id), s.quantity, &mut s.cursor),
        };
        let mut settlement = match book.confirmed_order(
            &key,
            &owner,
            side,
            qty,
            cursor,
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
                .sort_by_key(|(_, (_, time, ..))| group::fill_ms(time));
        }
        let before = self.closed;
        for (trade_id, (order, time, quantity, price, _)) in settlement.fills {
            // 同批中较早的行情属于上一次成交均价，先判定它，再重算阈值。
            if opening && !prices.is_empty() {
                let boundary = group::fill_ms(&time).unwrap_or(now);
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
    fn reconcile(&mut self, book: &Resident, now: i64, prices: &mut VecDeque<Observation>) {
        self.awaiting_fills = false;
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
        if self.rules.intent.is_some() && self.remaining() <= EPS && self.clear_id.is_empty() {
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
            match self.rules.basis {
                Basis::Last => "sizing",
                Basis::Bid => "bid",
                Basis::Ask => "ask",
            },
        ) {
            return Err(Error::unavailable(reason));
        }
        let price = match self.rules.basis {
            Basis::Last => q.row.1,
            Basis::Bid => q.row.2[0].0,
            Basis::Ask => q.row.3[0].0,
        };
        if !crate::runtime::conditional::aligned(price, self.tick) {
            return Err(Error::unavailable("价格不符合最小变价单位"));
        }
        Ok(price)
    }
}
// 一次扫描汇总每个受保护合约。只在恢复期间要求重新核验合约规格。
type Protected = HashMap<String, Option<f64>>;

impl Account {
    pub(in crate::runtime) fn conditional_status(&self, state: &str, reason: &str) {
        let mut b = self.protection.book.lock().unwrap();
        if b.status != state || b.reason != reason {
            b.status = state.into();
            b.reason = reason.into();
            b.changed(self);
        }
    }
    // 只贡献保护组知道的关联单号。委托缺口、查询额度和资产校准由账户统一处理。
    pub(in crate::runtime) fn protection_keys(&self, keys: &mut BTreeSet<Key>) -> Protected {
        let mut b = self.protection.book.lock().unwrap();
        let mut symbols = Protected::new();
        if b.status == "running" {
            let b = &mut *b;
            for g in b.groups.values() {
                let restore = b.recovering.get(&g.symbol).is_some_and(|s| s.is_err());
                let tick = symbols
                    .entry(g.symbol.clone())
                    .or_insert(restore.then_some(g.tick));
                // 若同一合约还在交接或有归属冲突，整组合约继续阻断。
                if g.bound_key != self.key || tick.is_some_and(|t| (t - g.tick).abs() > EPS) {
                    b.recovering
                        .insert(g.symbol.clone(), Err("保护组账户或最小价位不一致".into()));
                    *tick = None;
                    continue;
                }
                if b.sending.contains(&g.id) {
                    *tick = None;
                    continue;
                }
                if !restore && b.running.contains_key(&g.id) {
                    continue;
                }
                // Driver 结束后的在途委托和撤单都由账户继续核对。
                let parent =
                    (!g.entry_done && !g.parent.is_empty() && (restore || g.awaiting_report()))
                        .then_some(&g.parent);
                for id in parent.into_iter().chain(g.reserved.keys()) {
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
                    Ok(r) => Ok((r.trade_n, r.split)),
                    Err(e) if e.interrupts_recovery() => return Err(e),
                    Err(e) => Err(e.message),
                }
            };
            let mut b = self.protection.book.lock().unwrap();
            self.check_protection_generation(generation)?;
            if let Some(old) = b.recovering.get_mut(&symbol).filter(|v| **v != result) {
                *old = result;
                b.changed(self);
                self.emit(AccountEvent::Conditional);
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
}
