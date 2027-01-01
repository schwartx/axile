//! 条件单只有减仓权限。交易接口调用不持有条件单锁；授权前已落库，回执不明时只核对。
use super::{coordination::Action, *};
use crate::runtime::{
    broker::Broker,
    execution::reduction::Exit,
    quota::charge::{Meter, Waiting},
};
use crate::runtime::{quota::session::Scope, Permit as AccountPermit};
use axile_accounting::engine::{ExecutionRequest, PositionSide, Submission};

impl Account {
    pub(in crate::runtime) fn protection_slot(&self) -> Result<[AccountPermit; 3]> {
        let (slot, admission) = self.admission()?;
        let orders = self
            .orders
            .clone()
            .try_lock_owned()
            .map_err(|_| Error::busy("正在处理委托"))?;
        Ok([slot, admission, orders])
    }

    pub(super) fn dispatch_protection(
        &self,
        b: &Broker,
        generation: u64,
        g: Group,
        waiting: &mut Option<Waiting>,
    ) -> Result<()> {
        let previous = waiting.take();
        let slot = self.protection_slot()?;
        if self.execution_frame().execution_id.is_some() {
            return Ok(());
        }
        self.check_protection_generation(generation)?;
        self.current()?;
        if !self.ready()? || !self.symbol_open(&g.symbol)? {
            return Ok(());
        }
        let state = b.state()?;
        let price = if g.entry_done && state.market_available() {
            self.order_quote(b, &g.symbol, None, false)
                .ok()
                .filter(|q| {
                    q.timestamp >= g.price_since
                        && q.price_tick.is_none_or(|n| (n - g.tick).abs() <= EPS)
                })
                .and_then(|q| {
                    if g.long { &q.row.2 } else { &q.row.3 }
                        .first()
                        .map(|level| level.0)
                })
                .filter(|p| model::aligned(*p, g.tick))
        } else {
            None
        };
        let action = {
            let groups = self.conditional.book.lock().unwrap();
            if (g.entry_done && groups.running.contains_key(&g.symbol))
                || groups
                    .groups
                    .get(&g.id)
                    .is_none_or(|row| row.revision != g.revision)
            {
                return Ok(());
            }
            let book = self.ledger.lock();
            if book.awaiting_receipt(&g.symbol) {
                return Err(Error::unavailable("等待同合约报单回执"));
            }
            groups
                .route(&g, &book, price, state.split_positions)
                .map_err(|reason| {
                    let free = coordination::position(&book, &g.symbol, g.long)
                        .map_or_else(|| "待核对".into(), |(_, free)| free.to_string());
                    let elapsed = g
                        .winner
                        .and_then(|i| g.orders[i].triggered_ms)
                        .map_or(0, |at| (self.clock.ms() - at) / 1000);
                    let alert = if elapsed >= 30 {
                        " · 等待已超过 30 秒"
                    } else {
                        ""
                    };
                    Error::unavailable(format!("{reason} · 同向可平 {free}{alert}"))
                })?
        };
        let Action::Cancel { group, order } = &action else {
            let winner = g.winner.ok_or_else(|| Error::invalid("缺少退出条件"))?;
            let a = b.account()?;
            drop(slot);
            {
                let mut book = self.conditional.book.lock().unwrap();
                book.running.insert(g.symbol.clone(), g.id.clone());
                book.waits.remove(&g.id);
            }
            self.runtime.spawn_blocking(move || {
                let result = a.risk.scoped(&a, Scope::Conditional, || {
                    a.execute_exit(
                        &g.id,
                        &g.symbol,
                        generation,
                        &state,
                        g.tick,
                        g.orders[winner].config(),
                    )
                });
                let mut book = a.conditional.book.lock().unwrap();
                book.running.remove(&g.symbol);
                book.observed = None;
                if let Err(e) = result {
                    if book.groups.contains_key(&g.id)
                        && a.check_protection_generation(generation).is_ok()
                    {
                        book.waits.insert(g.id, (a.clock.ms() + 5000, e.message));
                        book.changed(&a);
                    }
                }
                a.conditional.wake.notify_one();
            });
            return Ok(());
        };
        self.risk.scoped(self, Scope::Conditional, || {
            let session = self
                .risk
                .primary()
                .ok_or_else(|| Error::unavailable("额度会话不可用"))?;
            let meter = Meter::new(&session);
            let key = (g.symbol.clone(), order.clone());
            // 撤单意图及其待查身份必须一起落库。恢复旧记录也只加入补查，不能再次撤单。
            let charge = self.update_group(group, |_, row| {
                let now = self.clock.ms();
                if !row.ready_to_act()
                    || (group != &g.id && (row.entry_done || &row.parent != order))
                {
                    return Err(Error::unavailable("冲突委托归属已变化，等待重新核对"));
                }
                if row
                    .cancel_backoff
                    .as_ref()
                    .is_some_and(|(id, until)| id == order && now < *until)
                {
                    return Err(Error::unavailable(format!("等待重试撤单 {order}")));
                }
                // 仅试取一次。额度不足时丢弃本次草稿，不写撤单意图，也不进入结果未知。
                let charge = if !self.ledger.lock().session.cancel_sent(&key) {
                    *waiting = previous;
                    Some(meter.try_cancel(&key, waiting, &self.conditional.wake)?)
                } else {
                    None
                };
                row.cancel_backoff = None;
                row.uncertain_cancel = Some(order.clone());
                if charge.is_some() {
                    row.log(now, format!("撤销冲突余单 {order}"));
                }
                Ok(charge)
            })?;
            self.conditional_wait(&g.id, None);
            let result = charge
                .map(|charge| b.cancel_metered(&key, None, &mut || self.current(), |_| Ok(charge)));
            if let Some(Err(e)) = result {
                self.update_group(group, |_, row| {
                    let now = self.clock.ms();
                    if e.details["cancel_rejected"] == true {
                        row.cancel_rejected = true;
                        row.log(now, format!("柜台拒绝撤单 {order} · {}", e.message));
                    } else if e.details["cancel_unknown"] == true
                        || self.ledger.lock().session.cancel_sent(&key)
                    {
                        row.log(now, format!("等待确认撤单终态 {order} · {}", e.message));
                    } else {
                        row.uncertain_cancel = None;
                        row.cancel_backoff = Some((order.clone(), now + 5000));
                        row.log(now, format!("撤单未发出 {order} · {}", e.message));
                    }
                    Ok(())
                })?;
            }
            self.residents.refresh();
            self.conditional.wake.notify_one();
            Ok(())
        })
    }

    pub(in crate::runtime) fn exit_request(
        &self,
        id: &str,
        first: Option<bool>,
        cap: Option<u64>,
    ) -> Result<(ExecutionRequest, String)> {
        let groups = self.conditional.book.lock().unwrap();
        let g = groups
            .groups
            .get(id)
            .ok_or_else(|| Error::missing("保护已结束"))?;
        let book = self.ledger.lock();
        let (free, (total, offset)) =
            groups.exit_capacity(&book, g, self.clock.shanghai(), first, 0.)?;
        // 单笔上限只限制物理委托，算法从整腿的可执行数量开始。
        let mut leg = g.lots.order_lots();
        leg.max = None;
        let quantity = leg
            .next_close(total, free)
            .map_err(|e| Error::unavailable(e.message))?;
        g.lots.slice(quantity, quantity, cap)?;
        Ok((
            ExecutionRequest {
                id: id.into(),
                symbol: g.symbol.clone(),
                side: if g.long {
                    PositionSide::Long
                } else {
                    PositionSide::Short
                },
                quantity,
                offset,
            },
            book.current_trading_day().into(),
        ))
    }

    pub(in crate::runtime) fn reserve_exit(&self, group: &str, sub: &Submission) -> Result<String> {
        self.update_group(group, |_, g| {
            let now = self.clock.ms();
            if g.live_exits().next().is_some() {
                g.reconcile(&self.ledger.lock(), now);
            }
            g.reserve(now, sub)
        })
    }

    // 取号后再按算法实际报价检查冲突。份额复核和发送登记共用同一份账本。
    pub(in crate::runtime) fn authorize_exit(
        &self,
        group: &str,
        exit: &Exit,
        sub: &Submission,
        id: &str,
        quote: &PriceData,
        begin: impl FnOnce(&mut Resident) -> Result<()>,
    ) -> Result<()> {
        if !id.is_empty() {
            self.update_group(group, |_, g| g.record_exit_id(id, self.clock.ms()))?;
        }
        let state = self.broker()?.state()?;
        let cap = self.order_cap(&exit.symbol)?;
        if state.parameter_model != exit.model
            || !state.market_available()
            || !self.symbol_open(&exit.symbol)?
        {
            return Err(Error::unavailable("退出交易时段或行情接口已变化"));
        }
        let groups = self.conditional.book.lock().unwrap();
        let g = groups
            .groups
            .get(group)
            .ok_or_else(|| Error::unavailable("保护已结束"))?;
        let mut book = self.ledger.lock();
        if !g.can_monitor()
            || g.blocked()
            || groups.recovering.contains_key(&g.symbol)
            || quote.timestamp < g.price_since
            || book.current_trading_day() != exit.day
            || g.live_exits().next().is_none()
            || sub.buy == g.long
            || book.pending(Some(&g.symbol)).iter().any(|r| {
                !g.live_exits()
                    .any(|e| e.order_id.as_ref() == Some(&r.key.1))
                    && (sub.market || !groups.independent(g, r, sub.price, state.split_positions))
            })
        {
            return Err(Error::unavailable("保护授权、行情或冲突委托已变化"));
        }
        let prior = (g.pending() - sub.quantity).max(0.);
        let (free, (total, offset)) =
            groups.exit_capacity(&book, g, self.clock.shanghai(), exit.today_first, prior)?;
        if offset != sub.offset || g.lots.slice(total, free, cap)? + EPS < sub.quantity {
            return Err(Error::unavailable("本组可平数量或今昨仓已变化"));
        }
        begin(&mut book)
    }
}
