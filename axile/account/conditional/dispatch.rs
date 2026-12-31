//! 条件单只有减仓权限。交易接口调用不持有条件单锁；授权前已落库，回执不明时只核对。
use super::*;
use crate::runtime::{
    broker::Broker, execution::pricing, price::validation::Validation, quota::charge::Meter,
};
use axile_accounting::{engine::Submission, session::OrderMetadata};
use axile_broker_abi::{AxOrderRequest, AxStr as S};

impl Account {
    pub(super) fn dispatch_protection(&self, b: &Broker, g: &Group) -> Result<()> {
        let Ok(_admission) = self.admission.try_lock() else {
            return Ok(());
        };
        let Ok(_orders) = self.orders.try_lock() else {
            return Ok(());
        };
        let progress = self.execution_frame();
        if progress.kind == "clear_positions" || !self.idle() {
            return Ok(());
        }
        let _slot = if progress.execution_id.is_none() {
            let Ok(slot) = self.slot.try_lock() else {
                return Ok(());
            };
            Some(slot)
        } else {
            None
        };
        self.current()?;
        if !self.ready()? || !self.conditional_open(&g.symbol)? {
            return Ok(());
        }
        if g.exits.iter().any(|e| !e.terminal) {
            return Ok(());
        }
        let mut cancel = vec![];
        {
            let groups = self.conditional.book.lock().unwrap();
            // 同合约上一组可能已经在柜台全成，等到账本与保护组都扣减后再算本组可平量。
            if groups.groups.values().any(|other| {
                other.id != g.id
                    && other.symbol == g.symbol
                    && other.exits.iter().any(|exit| !exit.terminal)
            }) {
                return Ok(());
            }
            let book = self.ledger.lock();
            if !g.entry_done {
                if !book
                    .pending(Some(&g.symbol))
                    .iter()
                    .any(|r| r.key.1 == g.parent)
                {
                    return Err(Error::unavailable("主单终态或成交未核清，暂停退出"));
                }
                cancel.push(g.parent.clone());
            }
            if g.winner.is_some() {
                for row in book.pending(Some(&g.symbol)) {
                    if row.key.1 == g.parent {
                        continue;
                    }
                    if groups.groups.values().any(|other| {
                        other.id != g.id
                            && other.symbol == g.symbol
                            && (other.parent == row.key.1
                                || other
                                    .exits
                                    .iter()
                                    .any(|e| e.order_id.as_ref() == Some(&row.key.1)))
                    }) {
                        // 其他保护组的主单和退出单只能由所属组撤销。
                        return Ok(());
                    }
                    let owner = book.order_execution(&row.key);
                    if owner.is_none()
                        || (owner != progress.execution_id.as_deref()
                            && owner != Some(&g.execution))
                    {
                        return Err(Error::unavailable(
                            "同合约存在其他来源的在途委托，禁止跨组撤平",
                        ));
                    }
                    cancel.push(row.key.1);
                }
            }
        }
        if let Some(order) = cancel.first() {
            let key = (g.symbol.clone(), order.clone());
            if g.cancel_sent.contains(order) {
                b.reconcile_order(&key, None)?;
                b.repair_order_trades(&key, None)?;
                if self.ledger.lock().terminal_order(&key).is_none() {
                    return self.update_group(&g.id, |row| {
                        row.uncertain_cancel = Some(order.clone());
                        row.log(self.clock.ms(), format!("等待确认撤单终态 {order}"));
                        Ok(())
                    });
                }
                self.conditional.wake.notify_one();
                return Ok(());
            }
            self.update_group(&g.id, |row| {
                row.cancel_sent.insert(order.clone());
                row.log(self.clock.ms(), format!("撤销冲突余单 {order}"));
                Ok(())
            })?;
            self.risk.scoped(self, "conditional", || {
                b.cancel_order(&key, None, None, &mut || self.current())
            })?;
            self.conditional.wake.notify_one();
            return Ok(());
        }
        if !g.entry_done || g.winner.is_none() || g.remaining <= EPS {
            return Ok(());
        }
        b.check_portfolio_orders(Some(&g.symbol))?;
        let Some(q) = b.host.quotes.get(&g.symbol) else {
            return Ok(());
        };
        if matches!(
            b.state()?.market_status.as_deref(),
            Some("disconnected" | "error" | "recovering")
        ) || q.valuation_reference
            || q.price_tick.is_some_and(|n| (n - g.tick).abs() > EPS)
            || Validation::new(self)
                .error(&g.symbol, Some(&q), "order")
                .is_some()
        {
            return Ok(());
        }
        let price = if g.long { q.row.2[0].0 } else { q.row.3[0].0 };
        let mut qty = self.exit_quantity(g)?;
        let state = b.state()?;
        let dual = state.parameter_model == "position_side";
        let offset_model = state.parameter_model == "offset";
        let mut contract = String::new();
        let mut unit = None;
        let mut offset = "close";
        if offset_model {
            let row = b
                .specs(std::slice::from_ref(&g.symbol))?
                .remove(&g.symbol)
                .ok_or_else(|| Error::unavailable("缺少合约规格"))?;
            let now = self.clock.shanghai();
            if (row.tick - g.tick).abs() > EPS
                || !row.current(&now.format("%Y%m%d").to_string())
                || (self.plugin.manifest["daily_limits"] == true
                    && row.limits_day != crate::runtime::schedule::trading_day(now)?)
            {
                return Err(Error::unavailable("合约规格或交易日已变化"));
            }
            let (policy, cap) = {
                let config = self.config.lock().unwrap();
                let policy: Option<crate::futures_close::FuturesClosePolicy> =
                    serde_json::from_value(config["futures_close_policy"].clone())?;
                (
                    policy.unwrap_or_default().resolve(&g.symbol, &row.exchange),
                    pricing::order_cap(&config["trade_rules"][&g.symbol]["max_single_order_size"])?,
                )
            };
            let limits = row.bounds(false, false);
            if let Some(max) = limits.1.into_iter().chain(cap).min() {
                qty = qty.min(max as f64)
            }
            (qty, offset) = axile_accounting::futures::plan_close(
                &self.ledger.lock(),
                &g.symbol,
                g.long,
                qty,
                &policy,
            )
            .map_err(Error::unavailable)?
            .first()
            .copied()
            .ok_or_else(|| Error::unavailable("没有可平数量"))?;
            pricing::check_volume(limits, qty, cap)?;
            unit = Some(row.multiplier);
            contract = row.key();
        }
        let order = Submission {
            buy: !g.long,
            market: false,
            quantity: qty,
            price,
            offset,
            side: dual.then_some(if g.long { "LONG" } else { "SHORT" }),
            reduce_only: dual,
            parent: None,
            handle: 0,
            intent: 0,
        };
        self.risk.scoped(self, "conditional", || {
            self.send_exit(b, g, order, &contract, unit)
        })
    }

    fn exit_quantity(&self, g: &Group) -> Result<f64> {
        let groups = self.conditional.book.lock().unwrap();
        let required: f64 = groups
            .groups
            .values()
            .filter(|x| x.symbol == g.symbol && x.long == g.long)
            .map(|x| x.opened - x.closed)
            .sum();
        let ledger = self.ledger.lock();
        ledger.check_submission(&g.symbol)?;
        if !ledger.pending(Some(&g.symbol)).is_empty() {
            return Err(Error::unavailable("仍有冲突委托未核清"));
        }
        let (_, l, s, fl, fs) = ledger.position_quantities(&g.symbol)?;
        let (held, free) = if g.long { (l, fl) } else { (s, fs) };
        if held + EPS < required + g.floor || free <= EPS {
            return Err(Error::unavailable("底仓、冻结或可平量与保护归属不符"));
        }
        Ok(g.remaining.min(free))
    }

    fn send_exit(
        &self,
        b: &Broker,
        g: &Group,
        sub: Submission,
        contract: &str,
        unit: Option<f64>,
    ) -> Result<()> {
        let session = self
            .risk
            .primary()
            .ok_or_else(|| Error::unavailable("额度会话不可用"))?;
        let symbol = g.symbol.as_str();
        let charge = Meter::new(&session).acquire("place_order", Some(symbol), None, None)?;
        let intent = self.update_group(&g.id, |row| {
            row.reserve(self.clock.ms(), sub.quantity, sub.price)
        })?;
        let request = AxOrderRequest {
            symbol: S::borrow(symbol),
            direction: S::borrow(if sub.buy { "BUY" } else { "SELL" }),
            order_type: S::borrow("LIMIT"),
            volume: sub.quantity,
            price: sub.price,
            offset: S::borrow(sub.offset),
            position_side: S::borrow(sub.side.unwrap_or_default()),
            reduce_only: sub.reduce_only.into(),
            instrument: S::borrow(contract),
            tick: g.tick,
            execution_id: S::borrow(&intent),
        };
        let token = self.ledger.lock().reserve_reduction(symbol, &sub)?;
        let mut authorized = false;
        let mut before = |id: &str| {
            self.current()?;
            let live = b.host.quotes.get(symbol);
            if !self.ready()?
                || !self.conditional_open(symbol)?
                || (self.plugin.manifest["signal"] != true
                    && matches!(
                        b.state()?.market_status.as_deref(),
                        Some("disconnected" | "error" | "recovering")
                    ))
                || live.as_ref().is_some_and(|q| {
                    q.valuation_reference || q.price_tick.is_some_and(|n| (n - g.tick).abs() > EPS)
                })
                || self.exit_quantity(g)? + EPS < sub.quantity
                || Validation::new(self)
                    .error(symbol, live.as_ref(), "order")
                    .is_some()
                || (self.plugin.manifest["daily_limits"] == true
                    && !live.is_some_and(|q| {
                        crate::runtime::price::validation::price_in_bounds(
                            sub.price,
                            g.tick,
                            q.lower_limit_price,
                            q.upper_limit_price,
                        )
                    }))
            {
                return Err(Error::unavailable("临发时行情、持仓或交易时段已变化"));
            }
            if !id.is_empty() {
                self.record_exit_id(g, id)?;
            }
            let mut book = self.ledger.lock();
            book.sending(symbol, token, id, unit)?;
            charge.confirm()?;
            authorized = true;
            Ok(())
        };
        let receipt = b.send(&session, &request, &mut before);
        let (mut book, cursor) = self.ledger.begin_report();
        let result = receipt.and_then(|r| {
            let key = r.key.clone();
            book.submitted(symbol, Some(token), r, self.clock.now())?;
            book.remember_metadata(
                key.clone(),
                OrderMetadata {
                    leg: None,
                    execution_id: Some(intent.clone()),
                    intent_id: Some(intent.clone()),
                    parent_order_id: (!g.parent.is_empty()).then(|| g.parent.clone()),
                    position_side: sub.side.map(String::from),
                    context: (
                        symbol.into(),
                        serde_json::json!({"conditional_group":g.id,"source":g.source}).to_string(),
                    ),
                },
            );
            if let Some(r) = self.ledger.replay() {
                r.capture_order(&book, &key, None, "submitted")
            }
            Ok(key.1)
        });
        let failed = result
            .as_ref()
            .err()
            .map(|e| {
                book.fail_send(
                    symbol,
                    token,
                    !authorized || e.details["order_rejected"] == true,
                )
            })
            .transpose();
        let recorded = self.ledger.finish_report(book, cursor);
        self.orders_changed();
        let charged = charge.finish(result.as_ref().err(), result.as_ref().ok().cloned());
        failed?;
        self.record_exit_id(g, &result?)?;
        recorded?;
        charged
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
