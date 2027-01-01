//! 条件单只有减仓权限。交易接口调用不持有条件单锁；授权前已落库，回执不明时只核对。
use super::{coordination::Action, *};
use crate::runtime::quota::session::Scope;
use crate::runtime::{
    broker::{Broker, Placement},
    execution::pricing,
    quota::charge::{Attempt, Meter},
};
use axile_accounting::engine::Submission;

impl Account {
    pub(super) fn dispatch_protection(
        &self,
        b: &Broker,
        generation: u64,
        g: &Group,
        attempt: &mut Attempt<'_>,
    ) -> Result<()> {
        let Ok(_admission) = self.admission.try_lock() else {
            return Ok(());
        };
        let Ok(_orders) = self.orders.try_lock() else {
            return Ok(());
        };
        // 调仓收尾会同时关闭流控会话和账本执行上下文，不能在派发中途切换。
        let Ok(_resources) = self.resources.try_lock() else {
            return Ok(());
        };
        let progress = self.execution_frame();
        if progress.kind == "clear_positions" || !self.idle() {
            return Ok(());
        }
        if let Some(run) = progress.execution_id.as_deref() {
            if !g.takeovers.contains(run) {
                // 触发决定和派发之间可能换轮。先持久化新归属、停旧腿，再按新版本派发。
                self.update_group(&g.id, |row| {
                    row.record_takeover(self.clock.ms(), Some(run));
                    Ok(())
                })?;
                return Ok(());
            }
        }
        let _slot = if progress.execution_id.is_none() {
            let Ok(slot) = self.slot.try_lock() else {
                return Ok(());
            };
            Some(slot)
        } else {
            None
        };
        self.check_protection_generation(generation)?;
        self.current()?;
        if !self.ready()? || !self.symbol_open(&g.symbol)? {
            return Ok(());
        }
        let split = b.state()?.split_positions;
        let price_hint = b
            .host
            .quotes
            .get(&g.symbol)
            .and_then(|q| g.exit_price(&q))
            .unwrap_or_default();
        let action = {
            let groups = self.conditional.book.lock().unwrap();
            if groups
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
            groups.route(g, &book, price_hint, split)
        };
        let cancel = match &action {
            Action::Exit => None,
            Action::Wait(reason) => {
                let free = coordination::position(&self.ledger.lock(), &g.symbol, g.long)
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
                self.conditional_wait(&g.id, Some(format!("{reason} · 同向可平 {free}{alert}")));
                return Ok(());
            }
            Action::Cancel { group, order } => {
                let key = (g.symbol.clone(), order.clone());
                if g.entry_done
                    && progress
                        .execution_id
                        .as_deref()
                        .is_some_and(|run| self.execution_cleaning(run, &key))
                {
                    self.conditional_wait(&g.id, Some(format!("等待原执行腿收回普通委托 {order}")));
                    return Ok(());
                }
                Some((group, key))
            }
        };
        self.risk.scoped(self, Scope::Conditional, || {
            let session = self
                .risk
                .primary()
                .ok_or_else(|| Error::unavailable("额度会话不可用"))?;
            let meter = Meter::new(&session);
            let Some((group, key)) = cancel else {
                return self.dispatch_exit(b, g, attempt, &meter);
            };
            let order = &key.1;
            // 撤单意图及其待查身份必须一起落库。恢复旧记录也只加入补查，不能再次撤单。
            let charge = self.update_group(group, |row| {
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
                let send = row.cancel_sent.insert(order.clone());
                // 仅试取一次。额度不足时丢弃本次草稿，不写撤单意图，也不进入结果未知。
                let charge = if send && !self.ledger.lock().session.cancel_sent(&key) {
                    Some(meter.poll(attempt, "cancel_order", &key.0, Some(&key.1))?)
                } else {
                    None
                };
                row.cancel_backoff = None;
                row.uncertain_cancel = Some(order.clone());
                row.record_takeover(now, progress.execution_id.as_deref());
                if charge.is_some() {
                    row.log(now, format!("撤销冲突余单 {order}"));
                }
                Ok(charge)
            })?;
            self.conditional_wait(&g.id, None);
            let result = charge
                .map(|charge| b.cancel_metered(&key, None, &mut || self.current(), |_| Ok(charge)));
            if let Some(Err(e)) = result {
                self.update_group(group, |row| {
                    let now = self.clock.ms();
                    if e.details["cancel_rejected"] == true {
                        row.cancel_rejected = true;
                        row.log(now, format!("柜台拒绝撤单 {order} · {}", e.message));
                    } else if e.details["cancel_unknown"] == true
                        || self.ledger.lock().session.cancel_sent(&key)
                    {
                        row.log(now, format!("等待确认撤单终态 {order} · {}", e.message));
                    } else {
                        row.cancel_sent.remove(order);
                        row.uncertain_cancel = None;
                        row.cancel_backoff = Some((order.clone(), now + 5000));
                        row.log(now, format!("撤单未发出 {order} · {}", e.message));
                    }
                    Ok(())
                })?;
            }
            self.conditional.wake.notify_one();
            Ok(())
        })
    }

    fn dispatch_exit(
        &self,
        b: &Broker,
        g: &Group,
        attempt: &mut Attempt<'_>,
        meter: &Meter<'_>,
    ) -> Result<()> {
        let symbol = g.symbol.as_str();
        b.check_portfolio_orders(Some(symbol))?;
        let state = b.state()?;
        let price = self
            .order_quote(b, symbol, None, false)
            .ok()
            .filter(|q| {
                state.market_available()
                    && q.timestamp >= g.price_since
                    && q.price_tick.is_none_or(|n| (n - g.tick).abs() <= EPS)
            })
            .and_then(|q| g.exit_price(&q));
        let Some(price) = price else {
            let side = if g.long { "买一" } else { "卖一" };
            self.conditional_wait(
                &g.id,
                Some(format!("已触发，等待有效{side}和盘口，尚未报单")),
            );
            return Ok(());
        };
        let cap = self.order_cap(symbol)?;
        let mut today_first = None;
        let instrument = if state.parameter_model == "offset" {
            let row = b
                .specs(std::slice::from_ref(&g.symbol))?
                .remove(&g.symbol)
                .ok_or_else(|| Error::unavailable("缺少合约规格"))?;
            if !row.tick.is_finite() || (row.tick - g.tick).abs() > EPS {
                return Err(Error::unavailable("合约最小价位已变化"));
            }
            let policy = pricing::close_policy(&self.config.lock().unwrap())?
                .resolve(&g.symbol, &row.exchange);
            let first = policy
                .today_first
                .ok_or_else(|| Error::invalid("平仓顺序无效"))?;
            today_first = policy.split.then_some(first);
            Some((row, cap))
        } else {
            None
        };
        // 试算与临发复核共享同一套保护份额和交易引擎拆单规则。
        let leg = |groups: &Book, book: &Resident, split, cap| {
            if book
                .pending(Some(symbol))
                .iter()
                .any(|row| !groups.independent(g, row, price, split))
            {
                return Err(Error::unavailable("仍有冲突委托未核清"));
            }
            let (free, (total, offset)) =
                groups.exit_capacity(book, g, self.clock.shanghai(), today_first)?;
            Ok((g.lots.slice(total, free, cap)?, offset))
        };
        let (qty, offset) = leg(
            &self.conditional.book.lock().unwrap(),
            &self.ledger.lock(),
            state.split_positions,
            cap,
        )?;
        let dual = state.parameter_model == "position_side";
        let sub = Submission::new(!g.long, false, qty, price, offset, dual);
        let (contract, unit) = pricing::submission_contract(self, &sub, instrument.as_ref())?;
        let charge = meter.poll(attempt, "place_order", symbol, None)?;
        self.conditional_wait(&g.id, None);
        // 原执行可能先取得同合约的发送占用。此时只等待，
        // 不能把一次本地竞争记成柜台拒单，或持久化并不存在的退出意图。
        let token = self.ledger.lock().reserve_reduction(symbol, &sub)?;
        let intent = match self.update_group(&g.id, |row| {
            if row.revision != g.revision {
                return Err(Error::unavailable("平仓前保护组已变化"));
            }
            row.reserve(self.clock.ms(), &sub)
        }) {
            Ok(id) => id,
            Err(e) => {
                self.ledger.lock().fail_send(symbol, token, true)?;
                return Err(e);
            }
        };
        let placement = Placement {
            symbol,
            order: &sub,
            ticket: token,
            instrument: &contract,
            tick: g.tick,
            execution: &intent,
            intent: intent.clone(),
            leg: None,
            parent: (!g.parent.is_empty()).then_some(g.parent.as_str()),
            conversion: None,
            context: serde_json::json!({"conditional_group":g.id,"source":g.source}),
        };
        let before = |id: &str| {
            self.current()?;
            if !id.is_empty() {
                self.record_exit_id(g, id)?;
            }
            let live = self.submission_quote(b, symbol, None, &sub, g.tick)?;
            let current = b.state()?;
            if !self.ready()?
                || !self.symbol_open(symbol)?
                || (self.plugin.manifest["signal"] != true && !current.market_available())
                || live.timestamp < g.price_since
            {
                return Err(Error::unavailable("临发时行情、持仓或交易时段已变化"));
            }
            // 取号落库期间可能收到成交或冻结变化，临发核量与发送登记共用同一份账本。
            let cap = self.order_cap(symbol)?;
            let groups = self.conditional.book.lock().unwrap();
            let mut book = self.ledger.lock();
            let (available, offset) = leg(&groups, &book, current.split_positions, cap)?;
            if current.parameter_model != state.parameter_model
                || offset != sub.offset
                || available + EPS < sub.quantity
            {
                return Err(Error::unavailable("临发时平仓方向或可平数量已变化"));
            }
            let _view = b.portfolio_orders(Some(symbol))?;
            book.sending(symbol, token, id, unit)?;
            Ok(())
        };
        self.place_order(b, charge, placement, before, |result| match result {
            Ok(id) => self.record_exit_id(g, &id),
            Err((kind, e)) => self.update_group(&g.id, |row| {
                row.end_exit(self.clock.ms(), Some((kind, &e.message)));
                Ok(())
            }),
        })
    }
    fn record_exit_id(&self, g: &Group, id: &str) -> Result<()> {
        self.update_group(&g.id, |row| {
            let last = row
                .exits
                .last_mut()
                .ok_or_else(|| Error::unavailable("退出意图丢失"))?;
            if last.order_id.as_deref().is_some_and(|old| old != id) {
                return Err(Error::unavailable("退出委托编号冲突"));
            }
            if last.order_id.is_none() {
                last.order_id = Some(id.into());
                row.log(self.clock.ms(), format!("退出委托 {id}"))
            }
            Ok(())
        })
    }
}

impl Group {
    fn exit_price(&self, q: &PriceData) -> Option<f64> {
        let levels = if self.long { &q.row.2 } else { &q.row.3 };
        levels.first().map(|level| level.0)
    }
}
