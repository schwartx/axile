//! 每个来源先取得额度和账本占用，再交给同一条报单和回执路径。
//! 只有临发授权与业务落账由来源负责。柜台可在返回回执前同步推送回报。
use super::*;
use axile_accounting::{assets::Conversion, engine::Submission, session::OrderMetadata};

pub(in crate::runtime) struct Placement<'a> {
    pub symbol: &'a str,
    pub order: &'a Submission,
    pub ticket: u64,
    pub instrument: &'a str,
    pub tick: f64,
    pub execution: &'a str,
    pub intent: String,
    pub leg: Option<std::num::NonZeroU64>,
    pub parent: Option<&'a str>,
    pub conversion: Option<Conversion>,
    pub context: Value,
}

impl Account {
    pub(in crate::runtime) fn place_order<T>(
        &self,
        broker: &Broker,
        charge: Charge,
        placement: Placement<'_>,
        mut authorize: impl FnMut(&str) -> Result<()> + Send,
        complete: impl FnOnce(Result<String>, bool) -> Result<T>,
    ) -> Result<T> {
        let Placement {
            symbol,
            order,
            ticket,
            instrument,
            tick,
            execution,
            intent,
            leg,
            parent,
            conversion,
            context,
        } = placement;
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
            instrument: S::borrow(instrument),
            tick,
            execution_id: S::borrow(execution),
        };
        let mut authorized = false;
        let mut send = || {
            broker.send(charge.session(), &request, &mut |id| {
                broker.check_portfolio_orders(Some(symbol))?;
                authorize(id)?;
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
        let (mut book, cursor) = self.ledger.begin_report();
        let result = receipt.and_then(|mut receipt| -> Result<String> {
            let key = receipt.key.clone();
            if conversion.is_some() {
                receipt.info.conversion = conversion;
            }
            book.submitted(symbol, Some(ticket), receipt, self.clock.now())?;
            book.remember_metadata(
                key.clone(),
                OrderMetadata {
                    leg,
                    execution_id: Some(execution.into()),
                    intent_id: Some(intent),
                    parent_order_id: parent.map(String::from),
                    position_side: order.side.map(String::from),
                    context: (symbol.into(), context.to_string()),
                },
            );
            if let Some(replay) = self.ledger.replay() {
                replay.capture_order(&book, &key, None, "submitted");
            }
            Ok(key.1)
        });
        let failure = if let Err(e) = &result {
            let rejected = e.details["order_rejected"] == true;
            let failure = book.fail_send(symbol, ticket, !authorized || rejected);
            // 同步拒单也可能与已收到的回报冲突，必须以账本核对结果为准。
            let outcome = match &failure {
                Ok(false) if !authorized => "blocked",
                Ok(false) if rejected => "rejected",
                _ => "unknown",
            };
            book.record_failure((
                crate::runtime::id(),
                "place_order".into(),
                outcome.into(),
                symbol.into(),
                None,
                e.message.clone(),
                self.clock.now(),
            ));
            failure
        } else {
            Ok(false)
        };
        let recorded = self.ledger.finish_report(book, cursor);
        self.orders_changed();
        // 三处都要完成。回执已入账后，持久化失败不能再次撤销发送占用。
        let charged = charge.finish(result.as_ref().err(), result.as_ref().ok().cloned());
        let completed = complete(result, !matches!(failure, Ok(false)));
        recorded?;
        charged?;
        failure?;
        completed
    }
}
