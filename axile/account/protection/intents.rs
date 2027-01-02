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

    pub(in crate::runtime) fn exit_request(
        &self,
        intent: &ExitIntent,
        first: Option<bool>,
        lots: axile_accounting::engine::OrderLots,
    ) -> Result<(ExecutionRequest, String)> {
        let id = intent.group_id.as_str();
        let groups = self.protection.book.lock().unwrap();
        let g = groups
            .groups
            .get(id)
            .filter(|g| g.entry_done && g.actionable() == Some(intent))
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
                g.can_monitor()
                    && !g.blocked()
                    && g.entry_done
                    && !b.sending.contains(group)
                    && !b
                        .waits
                        .get(group)
                        .is_some_and(|(at, _)| *at > self.clock.ms())
                    && g.rules
                        .intent
                        .as_ref()
                        .is_some_and(|i| i.id == exit.intent_id)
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
        let groups = self.protection.book.lock().unwrap();
        let g = groups
            .groups
            .get(group)
            .ok_or_else(|| Error::unavailable("保护已结束"))?;
        let mut book = self.ledger.lock();
        if !g.can_monitor()
            || g.rules
                .intent
                .as_ref()
                .is_none_or(|i| i.id != exit.intent_id)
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

// 账户认领一个已提交的决定。运行期间同组的重复交付和同合约的第二条减仓腿都不能启动。
pub(in crate::runtime) struct Claim {
    intent: ExitIntent,
    generation: u64,
    cancel_parent: bool,
}

impl Book {
    fn claim(&mut self, generation: u64, now: i64) -> (Vec<Claim>, Option<i64>) {
        let mut next = None;
        let mut work = Vec::new();
        for group in self.groups.values() {
            if self.sending.contains(&group.id) || self.recovering.contains_key(&group.symbol) {
                continue;
            }
            if let Some(at) = group.deadline().filter(|t| *t > now) {
                next = Some(next.map_or(at, |n: i64| n.min(at)));
            }
            let Some(intent) = group.actionable() else {
                continue;
            };
            if self.busy(group) {
                continue;
            }
            if let Some((at, _)) = self.waits.get(&group.id).filter(|(at, _)| *at > now) {
                next = Some(next.map_or(*at, |n| n.min(*at)));
                continue;
            }
            self.running.insert(group.id.clone(), group.symbol.clone());
            self.waits.remove(&group.id);
            work.push(Claim {
                intent: intent.clone(),
                generation,
                cancel_parent: !group.entry_done,
            });
        }
        (work, next.map(|t| t.saturating_mul(1000)))
    }
}

impl Account {
    // 订阅恢复和订单补查由 repair_resident_orders 统一进行。这里仅消费核清的账户快照。
    pub(in crate::runtime) fn claim_exits(
        &self,
        previous: Option<u64>,
    ) -> Result<(Vec<Claim>, Option<i64>)> {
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
            let mut b = self.protection.book.lock().unwrap();
            b.begin_recovery();
            for s in b.recovering.keys() {
                self.plugins.invalidate_contract(s, self.clock.time_us());
            }
            self.plugins.refresh();
        }
        self.conditional_status("running", "");
        let writer = self.protection_writer();
        let b = writer.book();
        let progress = self.execution_frame();
        let clearing = progress.kind == "clear_positions";
        self.check_protection_generation(generation)?;
        if clearing
            && b.groups
                .values()
                .any(|g| Some(&g.clear_id) != progress.execution_id.as_ref())
        {
            return Ok((vec![], None));
        }
        let (mut b, ledger) = writer.current(b)?;
        self.check_protection_generation(generation)?;
        if clearing {
            return Ok((vec![], None));
        }
        let now = self.clock.ms();
        let updates = b.check_coverage(&ledger, now, &broker);
        drop(ledger);
        b = writer.commit_changes(b, updates)?;
        Ok(b.claim(generation, now))
    }

    pub(in crate::runtime) fn consume_exit(&self, claim: Claim) {
        let Claim {
            intent,
            generation,
            cancel_parent,
        } = claim;
        let result = self.risk.scoped(self, Scope::Conditional, || {
            self.require_active()?;
            self.check_protection_generation(generation)?;
            self.current()?;
            if self.execution_frame().execution_id.is_some() || !self.symbol_open(&intent.symbol)? {
                return Err(Error::unavailable("退出交易时段或账户执行已变化"));
            }
            let broker = self.broker()?;
            if cancel_parent {
                self.cancel_protected_parent(&broker, &intent, generation)
            } else {
                self.execute_intent(&intent, generation, &broker.state()?)
            }
        });
        let mut book = self.protection.book.lock().unwrap();
        book.running.remove(&intent.group_id);
        book.observed = None;
        if let Err(e) = result {
            if book.groups.contains_key(&intent.group_id)
                && self.check_protection_generation(generation).is_ok()
            {
                book.waits
                    .insert(intent.group_id, (self.clock.ms() + RETRY_MS, e.message));
                book.changed(self);
            }
        }
        drop(book);
        self.plugins.refresh();
        self.wake_conditional();
    }

    fn cancel_protected_parent(
        &self,
        broker: &Broker,
        intent: &ExitIntent,
        generation: u64,
    ) -> Result<()> {
        let parent = intent
            .parent
            .as_ref()
            .ok_or_else(|| Error::unavailable("尚未取得主单身份"))?;
        let key = (intent.symbol.clone(), parent.clone());
        let mut slot = None;
        let result = broker.cancel_order(&key, None, None, &mut || {
            let guards = self.protection_slot()?;
            self.current()?;
            self.check_protection_generation(generation)?;
            self.update_group(&intent.group_id, |book, row| {
                if row.entry_done
                    || row.actionable() != Some(intent)
                    || book.recovering.contains_key(&intent.symbol)
                    || self.execution_frame().execution_id.is_some()
                    || !self.symbol_open(&intent.symbol)?
                {
                    return Err(Error::unavailable("主单保护已变化"));
                }
                let ledger = self.ledger.lock();
                if ledger.session.present(&key).is_none_or(|o| o.terminal())
                    || ledger.order_execution(&key) != Some(intent.source.as_str())
                {
                    return Err(Error::unavailable("等待本组主单核清"));
                }
                row.uncertain_cancel = Some(parent.clone());
                row.log(self.clock.ms(), format!("撤销主单余量 {parent}"));
                Ok(())
            })?;
            slot = Some(guards);
            Ok(())
        });
        if let (Some(_), Err(e)) = (&slot, &result) {
            self.update_group(&intent.group_id, |_, row| {
                if row.uncertain_cancel.as_ref() == Some(parent) {
                    if e.details["cancel_not_sent"] == true || e.details["cancel_rejected"] == true
                    {
                        row.uncertain_cancel = None;
                    }
                    row.log(self.clock.ms(), &e.message);
                }
                Ok(())
            })?;
        }
        result
    }
}
