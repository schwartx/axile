//! 每个来源先取得额度和账本占用，再交给同一条报单和回执路径。
//! 只有临发授权与业务落账由来源负责。柜台可在返回回执前同步推送回报。
use super::*;
use crate::runtime::{execution::pricing::OrderTerms, AccountEvent};
use crate::runtime::price::{
    validation::{price_in_bounds, Validation},
    PriceData,
};
use axile_accounting::{engine::Submission, market::MarketSession, session::OrderMetadata};

pub(in crate::runtime) struct Placement<'a> {
    pub journal: bool,
    pub symbol: &'a str,
    pub decision: Option<&'a PriceData>,
    pub order: &'a Submission,
    pub ticket: u64,
    pub terms: &'a OrderTerms,
    pub execution: &'a str,
    pub intent: String,
    pub leg: Option<std::num::NonZeroU64>,
    pub context: Value,
}

impl Account {
    // Driver 和常驻调用都已绑定各自的额度会话。排队期间不占用交接锁。
    pub(in crate::runtime) fn admit_order(
        &self,
        symbol: &str,
        order: &Submission,
        terms: &OrderTerms,
        ticket: Option<u64>,
    ) -> Result<Charge> {
        let session = self
            .risk
            .primary()
            .ok_or_else(|| Error::unavailable("额度会话已过期"))?;
        terms.validate(self, order)?;
        Meter::new(&session).acquire("place_order", Some(symbol), None, ticket)
    }

    // 决策快照和临发盘口分别校验。估值行情、已过有效期的推送都不能作为报单依据。
    pub(in crate::runtime) fn order_quote(
        &self,
        broker: &Broker,
        symbol: &str,
        decision: Option<&PriceData>,
        reference_only: bool,
        session: &MarketSession,
    ) -> Result<PriceData> {
        let checks = Validation::new(self);
        let live = broker
            .host
            .quotes
            .get(symbol)
            .ok_or_else(|| Error::blocked("COMMON.MARKET_DATA.UNAVAILABLE", "行情未就绪"))?;
        let purpose = if reference_only && self.plugin.manifest["daily_limits"] != true {
            "sizing"
        } else {
            "order"
        };
        // 即使休市最后一秒的推送仍在报价有效期内，也不能跨窗口用来下单。
        for (label, q) in [("决策报价", decision), ("最新行情", Some(&live))] {
            let Some(q) = q else { continue };
            let error = if session
                .opens
                .is_some_and(|start| q.timestamp < start.timestamp_millis())
            {
                Some("报价早于当前合约开盘时间")
            } else if q.valuation_reference
                || q.valid_until_us.is_some_and(|t| self.clock.time_us() >= t)
            {
                Some("报价仅供估值或已过期")
            } else {
                checks.error(symbol, Some(q), purpose)
            };
            if let Some(reason) = error {
                return Err(Error::blocked(
                    "COMMON.MARKET_DATA.UNAVAILABLE",
                    format!("{label}校验失败，{reason}"),
                ));
            }
        }
        Ok(live)
    }

    fn submission_quote(
        &self,
        broker: &Broker,
        symbol: &str,
        decision: Option<&PriceData>,
        order: &Submission,
        tick: f64,
        session: &MarketSession,
    ) -> Result<PriceData> {
        if order.market && self.instrument_kind() == "stock" && self.stock_auction() {
            return Err(Error::blocked(
                axile_accounting::conclusion::CLOSED,
                "集合竞价仅允许限价委托",
            ));
        }
        let live = self.order_quote(
            broker,
            symbol,
            decision,
            order.market && order.parent.is_none(),
            session,
        )?;
        if tick > 0.
            && live
                .price_tick
                .is_some_and(|v| !v.is_finite() || (v - tick).abs() > 1e-9)
            || !order.market
                && self.plugin.manifest["daily_limits"] == true
                && !price_in_bounds(
                    order.price,
                    tick,
                    live.lower_limit_price,
                    live.upper_limit_price,
                )
        {
            return Err(Error::invalid("委托价格不符合最小变价单位或涨跌停范围"));
        }
        Ok(live)
    }

    pub(in crate::runtime) fn reserve_order(
        &self,
        symbol: &str,
        owner: &str,
        key: &str,
        day: &str,
        request: &Value,
    ) -> Result<()> {
        axile_storage::resident::Intent {
            account: self.account_id,
            symbol,
            owner,
            key,
            day,
            time_us: self.clock.time_us(),
            request,
        }
        .reserve(&self.path)?;
        self.plugins
            .orders
            .store(true, std::sync::atomic::Ordering::Release);
        Ok(())
    }

    pub(in crate::runtime) fn place_order(
        &self,
        broker: &Broker,
        charge: Charge,
        placement: Placement<'_>,
        mut authorize: impl FnMut(&str, &PriceData) -> Result<()> + Send,
    ) -> Result<String> {
        let Placement {
            journal,
            decision,
            symbol,
            order,
            ticket,
            terms,
            execution,
            intent,
            leg,
            context,
        } = placement;
        let instrument = terms
            .instrument
            .as_ref()
            .map(|r| r.key())
            .unwrap_or_default();
        let tick = terms.tick.unwrap_or_default();
        let group = context["conditional_group"]
            .as_str()
            .or_else(|| context["group_id"].as_str());
        let save_receipt = |id: Option<&str>, state: &str, reason: Option<&str>| -> Result<_> {
            Ok(axile_storage::resident::receipt(
                &self.path,
                self.account_id,
                execution,
                &intent,
                id,
                state,
                reason,
                group.is_some() && state != "sending",
            )?)
        };
        let direction = if order.buy { "BUY" } else { "SELL" };
        let kind = if order.market { "MARKET" } else { "LIMIT" };
        let request = AxOrderRequest {
            symbol: S::borrow(symbol),
            direction: S::borrow(direction),
            order_type: S::borrow(kind),
            volume: order.quantity,
            price: order.price,
            offset: S::borrow(order.offset),
            position_side: S::borrow(order.side.unwrap_or_default()),
            reduce_only: order.reduce_only.into(),
            instrument: S::borrow(&instrument),
            tick,
            execution_id: S::borrow(execution),
        };
        let mut authorized = false;
        let mut send = || {
            broker.send(charge.session(), &request, &mut |id| {
                if journal && !id.is_empty() {
                    save_receipt(Some(id), "sending", None)?;
                }
                // 等额度和柜台取号后再次验证决策及实时盘口，所有插件共用。
                if let Some(row) = &terms.instrument {
                    row.check_trading_day(self)?;
                }
                let now = self.clock.shanghai();
                let session = self
                    .market_schedule
                    .regular_session(symbol, now)
                    .map_err(Error::unavailable)?;
                // 执行腿的窗口由计划冻结，可能包含已启用的股票竞价。
                if leg.is_none() && !session.allows(now) {
                    return Err(Error::unavailable("合约不在交易时段"));
                }
                let live =
                    self.submission_quote(broker, symbol, decision, order, tick, &session)?;
                authorize(id, &live)?;
                charge.confirm()?;
                authorized = true;
                Ok(())
            })
        };
        let receipt = if let Some(replay) = self.ledger.replay() {
            let fields = json!({"operation":"place_order","symbol":symbol,"quantity":order.quantity,
                "price":order.price,"direction":direction,"order_type":kind});
            replay.command(Some(execution), fields, send, |fields, receipt| {
                fields["order_id"] = json!(receipt.key.1)
            })
        } else {
            send()
        };
        let (mut book, cursor) = self.ledger.begin_report(Some(symbol));
        let result = receipt.and_then(|mut receipt| -> Result<String> {
            let key = receipt.key.clone();
            if let Some(c) = terms.conversion.as_deref() {
                receipt.info.conversion = Some(c.clone());
            }
            book.submitted(symbol, Some(ticket), receipt, self.clock.now())?;
            book.remember_metadata(
                key.clone(),
                OrderMetadata {
                    leg,
                    execution_id: Some(execution.into()),
                    intent_id: Some(intent.clone()),
                    parent_order_id: order.parent.as_ref().map(|p| p.0.clone()),
                    position_side: order.side.map(String::from),
                    context: (symbol.into(), context.to_string()),
                },
            );
            if let Some(replay) = self.ledger.replay() {
                replay.capture_order(&book, &key, None, "submitted");
            }
            Ok(key.1)
        });
        let mut failure = Ok(false);
        let mut state = "working";
        let result = result.map_err(|e| {
            let rejected = e.details["order_rejected"] == true;
            failure = book.fail_send(symbol, ticket, !authorized || rejected);
            // 同步拒单也可能与已收到的回报冲突，必须以账本核对结果为准。
            let label = match &failure {
                Ok(false) if rejected => "rejected",
                Ok(false) if !authorized => "blocked",
                _ => "unknown",
            };
            let retry = label == "blocked"
                && context.get("conditional_group").is_some()
                && matches!(
                    e.code,
                    tonic::Code::FailedPrecondition
                        | tonic::Code::Unavailable
                        | tonic::Code::Aborted
                        | tonic::Code::DeadlineExceeded
                );
            state = if retry || label == "unknown" {
                label
            } else {
                "rejected"
            };
            book.record_failure((
                crate::runtime::id(),
                "place_order".into(),
                label.into(),
                symbol.into(),
                None,
                e.message.clone(),
                self.clock.now(),
            ));
            e
        });
        let recorded = self.ledger.finish_report(book, cursor);
        self.orders_changed();
        // 三处都要完成。回执已入账后，持久化失败不能再次撤销发送占用。
        let charged = charge.finish(result.as_ref().err(), result.as_ref().ok().cloned());
        if journal {
            let saved = save_receipt(
                result.as_deref().ok(),
                state,
                result.as_ref().err().map(|e| e.message.as_str()),
            );
            self.emit(AccountEvent::PluginRefresh);
            self.notify(crate::runtime::Topic::Basic);
            let receipt = saved?;
            if let Some(id) = group {
                self.protection_receipt(id, receipt)?;
            }
        }
        recorded?;
        charged?;
        failure?;
        result
    }
}
