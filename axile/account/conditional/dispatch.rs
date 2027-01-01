//! 条件单只有减仓权限。交易接口调用不持有条件单锁；授权前已落库，回执不明时只核对。
use super::*;
use crate::runtime::{broker::Broker, execution::reduction::Exit};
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
        b: &Arc<Broker>,
        generation: u64,
        g: Group,
    ) -> Result<()> {
        self.check_protection_generation(generation)?;
        self.current()?;
        let state = b.state()?;
        let a = b.account()?;
        let b = b.clone();
        {
            let mut book = self.conditional.book.lock().unwrap();
            if book.busy(&g) {
                return Ok(());
            }
            if self.execution_frame().execution_id.is_some()
                || !self.symbol_open(&g.symbol)?
                || book.recovering.contains_key(&g.symbol)
                || book
                    .groups
                    .get(&g.id)
                    .is_none_or(|row| row.revision != g.revision)
            {
                return Err(Error::unavailable("保护组或交易时段已变化"));
            }
            book.running.insert(g.id.clone(), g.symbol.clone());
            book.waits.remove(&g.id);
        }
        // 撤单和退出一样，额度等待不持有账户槽，也不阻塞其他合约。
        self.runtime.spawn_blocking(move || {
            let result = a.risk.scoped(&a, Scope::Conditional, || {
                if g.entry_done {
                    return a.execute_exit(
                        &g.id,
                        &g.symbol,
                        generation,
                        &state,
                        g.tick,
                        g.orders[g.winner.unwrap()].config(),
                    );
                }
                // OTOCO 只撤自身尚未成交的主单，撤中成交仍由该组认领。
                let key = (g.symbol.clone(), g.parent.clone());
                let mut slot = None;
                let result = b.cancel_order(&key, None, None, &mut || {
                    let guards = a.protection_slot()?;
                    a.current()?;
                    a.check_protection_generation(generation)?;
                    a.update_group(&g.id, |book, row| {
                        if row.revision != g.revision
                            || !row.needs_action(a.clock.ms())
                            || book.recovering.contains_key(&g.symbol)
                            || a.execution_frame().execution_id.is_some()
                            || !a.symbol_open(&g.symbol)?
                        {
                            return Err(Error::unavailable("主单保护已变化"));
                        }
                        let ledger = a.ledger.lock();
                        if ledger.session.present(&key).is_none_or(|o| o.terminal())
                            || ledger
                                .order_execution(&key)
                                .is_some_and(|owner| owner != g.execution)
                        {
                            return Err(Error::unavailable("等待本组主单核清"));
                        }
                        row.uncertain_cancel = Some(g.parent.clone());
                        row.log(a.clock.ms(), format!("撤销主单余量 {}", g.parent));
                        Ok(())
                    })?;
                    slot = Some(guards);
                    Ok(())
                });
                if let (Some(_), Err(e)) = (&slot, &result) {
                    a.update_group(&g.id, |_, row| {
                        if row.uncertain_cancel.as_ref() == Some(&g.parent) {
                            if e.details["cancel_not_sent"] == true
                                || e.details["cancel_rejected"] == true
                            {
                                row.uncertain_cancel = None;
                            }
                            row.log(a.clock.ms(), &e.message);
                        }
                        Ok(())
                    })?;
                }
                result
            });
            let mut book = a.conditional.book.lock().unwrap();
            book.running.remove(&g.id);
            book.observed = None;
            if let Err(e) = result {
                if book.groups.contains_key(&g.id)
                    && a.check_protection_generation(generation).is_ok()
                {
                    book.waits
                        .insert(g.id, (a.clock.ms() + RETRY_MS, e.message));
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
        lots: axile_accounting::engine::OrderLots,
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
        let mut leg = lots;
        leg.max = None;
        let quantity = leg
            .next_close(total, free)
            .map_err(|e| Error::unavailable(e.message))?;
        lots.next_close(quantity, quantity)
            .map_err(|e| Error::invalid(e.message))?;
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
        let (b, ledger) = writer.current(writer.book())?;
        drop(ledger);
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

    // 份额复核和发送登记共用同一份账本。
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
            || !groups.sending.contains(group)
            || sub.buy == g.long
        {
            return Err(Error::unavailable("保护授权或行情已变化"));
        }
        let (free, (total, offset)) =
            groups.exit_capacity(&book, g, self.clock.shanghai(), exit.today_first)?;
        if offset != sub.offset
            || exit
                .lots
                .capped(cap)
                .next_close(total, free)
                .map_err(|e| Error::unavailable(e.message))?
                + EPS
                < sub.quantity
        {
            return Err(Error::unavailable("本组可平数量或今昨仓已变化"));
        }
        begin(&mut book)
    }
}
