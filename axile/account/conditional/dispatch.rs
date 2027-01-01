//! 条件单只有减仓权限。交易接口调用不持有条件单锁；授权前已落库，回执不明时只核对。
use super::{coordination::Action, *};
use crate::runtime::{
    broker::{Broker, BrokerState},
    execution::reduction::Exit,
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

    fn protection_action(
        &self,
        b: &Broker,
        state: &BrokerState,
        g: &Group,
        groups: &Book,
    ) -> Result<Action> {
        if self.execution_frame().execution_id.is_some()
            || !self.symbol_open(&g.symbol)?
            || groups.recovering.contains_key(&g.symbol)
            || groups
                .groups
                .get(&g.id)
                .is_none_or(|row| row.revision != g.revision)
        {
            return Err(Error::unavailable("保护组或交易时段已变化"));
        }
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
        let book = self.ledger.lock();
        if book.awaiting_receipt(&g.symbol) {
            return Err(Error::unavailable("等待同合约报单回执"));
        }
        groups
            .route(g, &book, price, state.split_positions)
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
            })
    }

    pub(super) fn dispatch_protection(
        &self,
        b: &Arc<Broker>,
        generation: u64,
        g: Group,
    ) -> Result<()> {
        self.check_protection_generation(generation)?;
        self.current()?;
        let state = b.state()?;
        let a = b.account()?;
        let b = b.clone();
        let action = {
            let mut book = self.conditional.book.lock().unwrap();
            if book.dispatch_at(&g, self.clock.ms()).is_none() {
                return Ok(());
            }
            let action = self.protection_action(&b, &state, &g, &book)?;
            book.running.insert(g.id.clone(), g.symbol.clone());
            book.waits.remove(&g.id);
            action
        };
        // 撤单和退出一样，额度等待不持有账户槽，也不阻塞其他合约。
        self.runtime.spawn_blocking(move || {
            let result = a.risk.scoped(&a, Scope::Conditional, || match &action {
                Action::Exit => a.execute_exit(
                    &g.id,
                    &g.symbol,
                    generation,
                    &state,
                    g.tick,
                    g.orders[g.winner.unwrap()].config(),
                ),
                Action::Cancel { group, order } => {
                    let key = (g.symbol.clone(), order.clone());
                    let mut slot = None;
                    let result = b.cancel_order(&key, None, None, &mut || {
                        let guards = a.protection_slot()?;
                        a.current()?;
                        a.check_protection_generation(generation)?;
                        a.update_group(group, |book, row| {
                            if !row.ready_to_act()
                                || a.protection_action(&b, &state, &g, book)? != action
                            {
                                return Err(Error::unavailable("冲突委托已变化"));
                            }
                            row.uncertain_cancel = Some(order.clone());
                            row.log(a.clock.ms(), format!("撤销冲突余单 {order}"));
                            Ok(())
                        })?;
                        slot = Some(guards);
                        Ok(())
                    });
                    if let (Some(_), Err(e)) = (&slot, &result) {
                        a.update_group(group, |_, row| {
                            if row.uncertain_cancel.as_ref() == Some(order) {
                                if e.details["cancel_rejected"] == true {
                                    row.cancel_rejected = true;
                                } else if e.details["cancel_unknown"] != true
                                    && !a.ledger.lock().session.cancel_sent(&key)
                                {
                                    row.uncertain_cancel = None;
                                }
                                row.log(a.clock.ms(), &e.message);
                            }
                            Ok(())
                        })?;
                    }
                    result
                }
            });
            let mut book = a.conditional.book.lock().unwrap();
            book.running.remove(&g.id);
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
        Ok(())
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
            groups.exit_capacity(&book, g, self.clock.shanghai(), first)?;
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

    pub(in crate::runtime) fn reserve_exit(
        &self,
        group: &str,
        owner: &str,
        exit: &Exit,
        request: &serde_json::Value,
    ) -> Result<String> {
        let writer = self.protection_writer();
        let b = writer.book();
        let key = b
            .groups
            .get(group)
            .filter(|g| {
                g.can_monitor() && !g.blocked() && g.entry_done && !b.sending.contains(group)
            })
            .and_then(Group::exit_key)
            .ok_or_else(|| Error::unavailable("保护份额不可用"))?;
        drop(b);
        self.reserve_order(&exit.symbol, owner, &key, &exit.day, request)?;
        writer.book().sending.insert(group.to_owned());
        Ok(key)
    }

    // 取号后再按算法实际报价检查冲突。份额复核和发送登记共用同一份账本。
    pub(in crate::runtime) fn authorize_exit(
        &self,
        group: &str,
        exit: &Exit,
        sub: &Submission,
        quote: &PriceData,
        begin: impl FnOnce(&mut Resident) -> Result<()>,
    ) -> Result<()> {
        let state = self.broker()?.state()?;
        let cap = self.order_cap(&exit.symbol)?;
        if state.parameter_model != exit.model
            || !state.market_available()
            || !self.symbol_open(&exit.symbol)?
        {
            return Err(Error::unavailable("退出交易时段或行情接口已变化"));
        }
        let groups = self.conditional.book.lock().unwrap();
        let mut g = groups
            .groups
            .get(group)
            .cloned()
            .ok_or_else(|| Error::unavailable("保护已结束"))?;
        let mut book = self.ledger.lock();
        if g.live_exits().next().is_some() {
            g.reconcile(&book, self.clock.ms());
        }
        let owner = format!("exit:{group}");
        if !g.can_monitor()
            || g.blocked()
            || groups.recovering.contains_key(&g.symbol)
            || quote.timestamp < g.price_since
            || book.current_trading_day() != exit.day
            || !groups.sending.contains(group)
            || sub.buy == g.long
            || book.pending(Some(&g.symbol)).iter().any(|r| {
                book.managed_owner(&r.key) != Some(owner.as_str())
                    && (sub.market || !groups.independent(&g, r, sub.price, state.split_positions))
            })
        {
            return Err(Error::unavailable("保护授权、行情或冲突委托已变化"));
        }
        let (free, (total, offset)) =
            groups.exit_capacity(&book, &g, self.clock.shanghai(), exit.today_first)?;
        if offset != sub.offset || g.lots.slice(total, free, cap)? + EPS < sub.quantity {
            return Err(Error::unavailable("本组可平数量或今昨仓已变化"));
        }
        begin(&mut book)
    }
}
