//! 条件单只有减仓权限。交易接口调用不持有条件单锁；授权前已落库，回执不明时只核对。
use super::{coordination::Action, *};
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
        // 调仓收尾会同时关闭流控会话和账本执行上下文，不能在派发中途切换。
        let Ok(_resources) = self.resources.try_lock() else {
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
        let split = b.state()?.split_positions;
        let price_hint = b
            .host
            .quotes
            .get(&g.symbol)
            .and_then(|q| {
                if g.long {
                    q.row.2.first().map(|l| l.0)
                } else {
                    q.row.3.first().map(|l| l.0)
                }
            })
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
            let action = {
                let book = self.ledger.lock();
                let rows = book.pending(Some(&g.symbol));
                let independent = rows
                    .iter()
                    .filter(|r| groups.independent(g, r, price_hint, split))
                    .map(|r| r.key.1.as_str())
                    .collect::<Vec<_>>();
                groups.route(
                    g,
                    rows.iter()
                        .map(|r| (r.key.1.as_str(), book.order_execution(&r.key))),
                    progress.execution_id.as_deref(),
                    &independent,
                )
            };
            action
        };
        if let Action::Wait(reason) = action {
            let held = self
                .ledger
                .lock()
                .position_quantities(&g.symbol)
                .ok()
                .map(|(_, _, _, l, s)| if g.long { l } else { s });
            let free = held.map_or_else(|| "待核对".into(), |n| n.to_string());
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
        if let Action::Cancel(ref order) = action {
            self.conditional_wait(&g.id, None);
            let key = (g.symbol.clone(), order.clone());
            let result = if g.cancel_sent.contains(order) {
                // 重启也只查单，不重复撤销。
                b.reconcile_order(&key, None)
                    .and_then(|_| b.repair_order_trades(&key, None))
            } else {
                self.update_group(&g.id, |row| {
                    row.retry_cancel = None;
                    row.cancel_sent.insert(order.clone());
                    row.log(self.clock.ms(), format!("撤销冲突余单 {order}"));
                    Ok(())
                })?;
                self.risk.scoped(self, "conditional", || {
                    b.cancel_order(&key, None, None, &mut || self.current())
                })
            };
            if result.is_err() || g.cancel_sent.contains(order) {
                self.update_group(&g.id, |row| {
                    if let Err(e) = &result {
                        if !g.cancel_sent.contains(order) && e.details["cancel_rejected"] == true {
                            row.cancel_rejected = true;
                            row.uncertain_cancel = Some(order.clone());
                            row.log(
                                self.clock.ms(),
                                format!("柜台拒绝撤单 {order} · {}", e.message),
                            );
                            return Ok(());
                        }
                        if !g.cancel_sent.contains(order) && e.details["cancel_unknown"] != true {
                            row.cancel_sent.remove(order);
                            let msg = format!("撤单未发出 {} · {}", order, e.message);
                            row.log(self.clock.ms(), &msg);
                            row.retry_cancel = Some((msg, self.clock.ms() + 5000));
                            return Ok(());
                        }
                    }
                    row.uncertain_cancel = Some(order.clone());
                    let reason = result.err().map(|e| e.message).unwrap_or_default();
                    row.log(
                        self.clock.ms(),
                        format!("等待确认撤单终态 {order} {reason}"),
                    );
                    Ok(())
                })?;
            }
            self.conditional.wake.notify_one();
            return Ok(());
        }
        if !g.entry_done || g.winner.is_none() || g.remaining <= EPS {
            return Ok(());
        }
        b.check_portfolio_orders(Some(&g.symbol))?;
        let wait_book = || {
            self.conditional_wait(
                &g.id,
                Some(format!(
                    "已触发，等待有效{}和盘口，尚未报单",
                    if g.long { "买一" } else { "卖一" }
                )),
            )
        };
        let Some(q) = b.host.quotes.get(&g.symbol) else {
            wait_book();
            return Ok(());
        };
        if matches!(
            b.state()?.market_status.as_deref(),
            Some("disconnected" | "error" | "recovering")
        ) || q.timestamp < g.price_since
            || q.valuation_reference
            || q.price_tick.is_some_and(|n| (n - g.tick).abs() > EPS)
            || Validation::new(self)
                .error(&g.symbol, Some(&q), "order")
                .is_some()
        {
            wait_book();
            return Ok(());
        }
        let price = if g.long { q.row.2[0].0 } else { q.row.3[0].0 };
        let mut qty = self.exit_quantity(g, price, split)?;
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
            if policy.split {
                let day = crate::runtime::schedule::trading_day(now)?;
                let (today, yesterday) = g.buckets(&day)?;
                let today_first = policy
                    .today_first
                    .ok_or_else(|| Error::invalid("平仓顺序无效"))?;
                let use_today = if today_first {
                    today > 0.
                } else {
                    yesterday <= 0.
                };
                qty = qty.min(if use_today { today } else { yesterday });
                offset = if use_today {
                    "close_today"
                } else {
                    "close_yesterday"
                };
                self.validate_bucket(g, qty, use_today)?;
            } else {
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
            }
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
        self.conditional_wait(&g.id, None);
        self.risk.scoped(self, "conditional", || {
            self.send_exit(b, g, order, &contract, unit)
        })
    }

    fn validate_bucket(&self, g: &Group, qty: f64, today: bool) -> Result<()> {
        let day = crate::runtime::schedule::trading_day(self.clock.shanghai())?;
        let groups = self.conditional.book.lock().unwrap();
        let mut assigned = (0., 0.);
        for row in groups
            .groups
            .values()
            .filter(|r| r.symbol == g.symbol && r.long == g.long)
        {
            let (t, y) = row.buckets(&day)?;
            assigned.0 += t;
            assigned.1 += y;
        }
        let (td, yd) = self
            .ledger
            .lock()
            .account
            .futures(&g.symbol, Some(g.long))
            .and_then(|p| p.available_split(g.long))
            .map_err(Error::unavailable)?;
        let own = g.buckets(&day)?;
        if td < assigned.0 || yd < assigned.1 || qty > if today { own.0 } else { own.1 } {
            return Err(Error::unavailable("今昨仓可平量与各组份额尚未核清"));
        }
        Ok(())
    }
    fn exit_quantity(&self, g: &Group, price: f64, split: bool) -> Result<f64> {
        // 再次核对当前账户限制，包括恢复自旧检查点的保护组。
        let mut lots = g
            .lots
            .clone()
            .ok_or_else(|| Error::unavailable("缺少退出交易规则"))?;
        lots.apply_cap(self.exit_cap(&g.symbol)?);
        let groups = self.conditional.book.lock().unwrap();
        let coverage = groups.coverage(g);
        let ledger = self.ledger.lock();
        ledger.check_submission(&g.symbol)?;
        if ledger
            .pending(Some(&g.symbol))
            .iter()
            .any(|row| !groups.independent(g, row, price, split))
        {
            return Err(Error::unavailable("仍有冲突委托未核清"));
        }
        let (_, l, s, fl, fs) = ledger.position_quantities(&g.symbol)?;
        let (held, free) = if g.long { (l, fl) } else { (s, fs) };
        let available = g.sellable(self.clock.shanghai())?;
        if available <= EPS {
            return Err(Error::unavailable("本组买入股份尚未解冻，等待可卖日"));
        }
        let capacity = coverage.capacity(g, held, free.min(available))?;
        lots.slice(g.remaining - g.pending, capacity)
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
            if row.revision != g.revision {
                return Err(Error::unavailable("平仓前保护组已变化"));
            }
            let id = row.reserve(self.clock.ms(), sub.quantity, sub.price)?;
            row.exits.last_mut().unwrap().offset = sub.offset.into();
            Ok(id)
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
        let reservation = self.ledger.lock().reserve_reduction(symbol, &sub);
        let token = match reservation {
            Ok(token) => token,
            Err(e) => return self.exit_failure(g, false, e.into()),
        };
        let mut authorized = false;
        let mut before = |id: &str| {
            self.current()?;
            if matches!(sub.offset, "close_today" | "close_yesterday") {
                self.validate_bucket(g, sub.quantity, sub.offset == "close_today")?;
            }
            let live = b.host.quotes.get(symbol);
            if !self.ready()?
                || !self.conditional_open(symbol)?
                || (self.plugin.manifest["signal"] != true
                    && matches!(
                        b.state()?.market_status.as_deref(),
                        Some("disconnected" | "error" | "recovering")
                    ))
                || live.as_ref().is_some_and(|q| {
                    q.timestamp < g.price_since
                        || q.valuation_reference
                        || q.price_tick.is_some_and(|n| (n - g.tick).abs() > EPS)
                })
                || self.exit_quantity(g, sub.price, b.state()?.split_positions)? + EPS
                    < sub.quantity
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
        if let Err(e) = result {
            let unknown = !matches!(failed, Ok(Some(false)));
            self.exit_failure(g, unknown, e)?;
            recorded?;
            return charged;
        }
        self.record_exit_id(g, &result?)?;
        recorded?;
        charged
    }
    fn exit_failure(&self, g: &Group, unknown: bool, e: Error) -> Result<()> {
        self.update_group(&g.id, |row| {
            row.failed_exit(self.clock.ms(), unknown, &e.message);
            Ok(())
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
