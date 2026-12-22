//! Broker commands execute on the worker that owns the quota reservation.
//! Neither foreign calls nor synchronous reports run under a Python borrow.
use super::{
    driver::{Response, Run, Snapshot},
    pricing,
};
use crate::runtime::{broker::Broker, price::validation, quota::charge::Charge, Error, Result};
use axile_accounting::{
    assets,
    engine::{Action, Cleanup, Command, Failure, Reply, Submission},
    session::OrderMetadata,
};
use axile_broker_abi::{AxOrderRequest, AxStr as S};
use serde_json::{json, Value};

fn blocked(code: &str, msg: impl Into<String>) -> Error {
    let mut e = Error::unavailable(msg);
    e.details["code"] = json!(code);
    e.details["blocked"] = json!(true);
    e
}

fn authorize(run: &Run, cmd: &Command, valuable: Option<bool>) -> Result<bool> {
    let clock = &run.control.clock;
    run.engine
        .authorize(&run.key, cmd, clock.monotonic(), clock.ms(), valuable)
        .map_err(|f| {
            let mut e = blocked(&f.code, f.message);
            e.details["blocked"] = json!(f.blocked);
            e.details["retry_after"] = json!(f.retry_after);
            e
        })
}

pub(super) fn perform(run: &Run, b: &Broker, cmd: &Command) -> Response {
    match execute(run, b, cmd) {
        Ok(reply) => Response::Success(reply),
        Err(e) if e.details["requires_session_recovery"] == true => Response::Fatal(e),
        Err(e) => {
            let code = if e.details["order_rejected"] == true {
                "COMMON.ORDER.REJECTED"
            } else {
                e.reason().unwrap_or("COMMON.EXECUTION.ERROR")
            };
            let f = Failure {
                code: code.into(),
                message: e.message.clone(),
                blocked: e.details["blocked"] == true || code == "COMMON.ACCOUNT_CONTROL.BLOCKED",
                retry_after: e.details["retry_after"].as_f64(),
            };
            Response::Failed(e, f)
        }
    }
}

fn execute(run: &Run, b: &Broker, cmd: &Command) -> Result<Reply> {
    let mut reply = Reply::default();
    let ticket = Some(cmd.ticket);
    match &cmd.action {
        Action::Subscribe(symbols) => {
            let mut quotes = b.quotes(
                &symbols.iter().map(String::as_str).collect::<Vec<_>>(),
                true,
            )?;
            let mut strategies = run.strategies.lock().unwrap();
            for symbol in symbols {
                let strategy = strategies
                    .get_mut(symbol)
                    .ok_or_else(|| Error::internal("未规划的订阅"))?;
                strategy.initial = quotes.remove(symbol);
            }
        }
        Action::Submit(sub) => reply.id = Some(submit(run, b, cmd, sub)?),
        Action::Cancel(key, _) | Action::Cleanup(Cleanup::Cancel(key)) => {
            let reserved = matches!(cmd.action, Action::Cancel(..));
            if reserved && !authorize(run, cmd, None)? {
                return Ok(reply);
            }
            let mut before = || {
                if reserved && !authorize(run, cmd, None)? {
                    return Err(blocked(
                        "COMMON.EXECUTION.CANCELLED",
                        "原单已终态，无需撤销",
                    ));
                }
                Ok(())
            };
            if !b.cancel_order(key, "", reserved.then_some(cmd.ticket), &mut before)? {
                return Err(Error::unavailable("撤单失败，订单终态尚未确认"));
            }
        }
        Action::CheckOrders => {
            run.checkpoint()?;
            if b.state()?["connected"] != true || !run.engine.ledger.lock().orders_idle(false) {
                return Err(Error::unavailable("规划后出现未决委托或成交，请重新执行"));
            }
        }
        Action::Exercise(..) | Action::QueryExercise(_) => {
            let result = exercise(run, b, cmd)?;
            if !result.is_null() {
                let id = result["order_ref"]
                    .as_str()
                    .ok_or_else(|| Error::invalid("行权回报缺少编号"))?
                    .to_owned();
                let status = result["status"]
                    .as_str()
                    .ok_or_else(|| Error::invalid("行权回报缺少状态"))?
                    .to_owned();
                run.strategies
                    .lock()
                    .unwrap()
                    .get_mut(&cmd.symbol)
                    .unwrap()
                    .option = Some((id.clone(), status.clone()));
                reply.id = Some(id);
                reply.exercise_status = Some(status);
            }
        }
        Action::RefreshCash => refresh(run, b)?,
        Action::QueryOrders => b.refresh_orders(None, ticket)?,
        Action::Reconcile(key) => b.reconcile_order(key, ticket)?,
        Action::Trades(key) => b.repair_order_trades(key, ticket)?,
        Action::Cleanup(Cleanup::Query(s)) => b.refresh_orders(Some(s), None)?,
        Action::Cleanup(Cleanup::Reconcile(key)) => b.reconcile_order(key, None)?,
        Action::Plan(_) => return super::planning::plan(run, cmd),
        Action::Launch => unreachable!(),
        Action::Stop(unconfirmed, rows) => {
            let mut error = run.checkpoint().err().unwrap_or_else(|| {
                Error::terminated(
                    json!({"mode":"graceful","reason":"执行已到截止时间","trigger":"timeout"}),
                )
            });
            let Some(stop) = error.details.get_mut("termination") else {
                return Err(error);
            };
            stop["cancel_unconfirmed"] = json!(unconfirmed);
            stop["cancel_attempted"] = json!(rows.iter().any(|r| r.1 != "restricted"));
            stop["cancel_outcomes"] = json!({});
            stop["cancel_details"] = json!({});
            let mut failed = Vec::new();
            for ((symbol, id), status, reason, terminal, issue) in rows {
                let key = format!("{symbol}:{id}");
                stop["cancel_outcomes"][&key] = json!({"request_status":status,"reason":reason,"terminal":terminal,"query_error":issue});
                if !terminal {
                    stop["cancel_details"][&key] = json!(issue.as_ref().unwrap_or(reason));
                }
                if *status == "failed" {
                    failed.push(id);
                }
            }
            stop["cancel_failed_order_ids"] = json!(failed);
            return Err(error);
        }
    }
    Ok(reply)
}

fn refresh(run: &Run, b: &Broker) -> Result<()> {
    let ledger = &run.engine.ledger;
    let basis = (|| {
        if !ledger.lock().settled() {
            return Err(Error::unavailable("委托与成交尚未核清，暂不可用整户持仓"));
        }
        b.assets(Some(&run.key), true)?;
        let row = ledger.assets(None, Some(&run.key))?;
        if !matches!(
            assets::settlement(&row.0, row.1.iter()),
            assets::Settlement::Confirmed
        ) {
            return Err(Error::unavailable("最终持仓尚未确认"));
        }
        Ok(row)
    })();
    match basis {
        Ok(row) => {
            *run.snapshot.lock().unwrap() = Snapshot(row);
            Ok(())
        }
        Err(e) => {
            let empty = super::ledger::snapshot::unavailable(run.control.clock.now());
            *run.snapshot.lock().unwrap() = Snapshot((empty, Vec::new()));
            if e.details["requires_session_recovery"] == true {
                return Err(e);
            }
            Err(blocked("COMMON.POSITION.UNCONFIRMED", e.message))
        }
    }
}

fn exercise(run: &Run, b: &Broker, cmd: &Command) -> Result<Value> {
    let (action, qty) = match &cmd.action {
        Action::QueryExercise(id) => return Ok(b.query("query_exercise", json!(id))?.value),
        Action::Exercise(action, qty, _) => (action, *qty),
        _ => unreachable!(),
    };
    let symbol = &cmd.symbol;
    let option = b
        .specs(std::slice::from_ref(symbol))?
        .remove(symbol)
        .ok_or_else(|| Error::invalid("缺少期权合约"))?;
    let underlying = option
        .dependency()
        .ok_or_else(|| Error::invalid("缺少期权标的"))?;
    let op = match action.as_str() {
        "exercise" => "option_exercise",
        "abandon" => "option_abandon",
        "self_close" => "option_self_close",
        _ => return Err(Error::invalid("未知期权指令")),
    };
    let charge = Charge::acquire(&run.session, op, Some(symbol), None, None, &Value::Null)?;
    let result = (|| {
        run.checkpoint()?;
        let valuable = if cmd.requires_valuation() {
            let quotes = b.quotes(&[&underlying], false)?;
            let price = quotes
                .get(&underlying)
                .map(|q| q.row.1)
                .filter(|p| *p > 0.)
                .ok_or_else(|| Error::unavailable("行权标的缺少行情"))?;
            let strike = option
                .strike
                .filter(|v| *v > 0.)
                .ok_or_else(|| Error::invalid("期权行权价无效"))?;
            Some(match option.option_type.as_str() {
                "1" => price > strike,
                "2" => price < strike,
                _ => return Err(Error::invalid("未知期权类型")),
            })
        } else {
            None
        };
        authorize(run, cmd, valuable)?;
        let a = b.account()?;
        a.ledger.lock().require_order_session(Some(&run.key))?;
        a.ledger.lock().invalidate();
        a.changed("BALANCE");
        Ok(b.query(
            "exercise",
            json!({"symbol":symbol,"action":action,"volume":qty,"exchange":option.exchange}),
        )?
        .value)
    })();
    charge.finish(result.as_ref().err(), None)?;
    result
}

fn submit(run: &Run, b: &Broker, cmd: &Command, sub: &Submission) -> Result<String> {
    let symbol = &cmd.symbol;
    let quote = b
        .streams()
        .decision(symbol, cmd.leg, sub.intent)
        .ok_or_else(|| blocked("COMMON.EXECUTION.CANCELLED", "发送请求已撤回"))?;
    let a = b.account()?;
    let ledger = &a.ledger;
    let (conversion, instrument, algorithm, tick) = {
        let strategies = run.strategies.lock().unwrap();
        let s = &strategies[symbol];
        (
            s.conversion.as_deref().cloned(),
            s.instrument.clone(),
            s.name.clone(),
            s.tick,
        )
    };
    let mut contract = String::new();
    let mut multiplier = None;
    if let Some((row, cap)) = &instrument {
        let now = a.clock.shanghai();
        if !row.current(&now.format("%Y%m%d").to_string())
            || (a.descriptor()["daily_limits"] == true
                && row.limits_day != crate::runtime::schedule::trading_day(now)?)
        {
            return Err(Error::invalid("合约资料已过期，请重新生成计划"));
        }
        pricing::check_volume(row, sub.quantity, sub.market, *cap)?;
        contract = row.key();
        multiplier = Some(row.multiplier);
    }
    let side = if sub.buy { "BUY" } else { "SELL" };
    let kind = if sub.market { "MARKET" } else { "LIMIT" };
    let request = AxOrderRequest {
        symbol: S::borrow(symbol),
        direction: S::borrow(side),
        order_type: S::borrow(kind),
        volume: sub.quantity,
        price: sub.price,
        offset: S::borrow(sub.offset),
        position_side: S::borrow(sub.side.unwrap_or_default()),
        reduce_only: sub.reduce_only.into(),
        instrument: S::borrow(&contract),
        tick: tick.unwrap_or_default(),
        execution_id: S::borrow(&run.key),
    };
    let ticket = Some(cmd.ticket);
    let charge = Charge::acquire(
        &run.session,
        "place_order",
        Some(symbol),
        None,
        ticket,
        &Value::Null,
    )?;
    let session = match ledger.lock().begin_send(symbol.clone(), ticket) {
        Ok(s) => s,
        Err(e) => {
            let e = Error::from(e);
            charge.finish(Some(&e), None)?;
            return Err(e);
        }
    };
    let mut sent = false;
    let mut registered = None;
    let mut before = |id: &str| {
        run.checkpoint()?;
        authorize(run, cmd, None)?;
        if !super::planning::allows(
            &run.inputs.deadlines,
            symbol,
            run.control.clock.time_us() as f64 / 1e6,
        ) {
            return Err(blocked(
                axile_accounting::conclusion::CLOSED,
                axile_accounting::conclusion::CLOSED_MESSAGE,
            ));
        }
        if a.market_schedule == axile_accounting::market::MarketSchedule::CnStock {
            if sub.market && a.stock_auction() {
                return Err(blocked(
                    axile_accounting::conclusion::CLOSED,
                    "集合竞价仅允许限价委托",
                ));
            }
            if !sub.buy {
                let available = ledger
                    .lock()
                    .execution_position(symbol, Some(&run.key))?
                    .ok_or_else(|| Error::unavailable("卖平前持仓未核清，请重新查询可平数量"))?
                    .3;
                if available + 1e-9 < sub.quantity {
                    return Err(Error::invalid(format!(
                        "{symbol} 卖出数量 {} 超过可卖数量 {available}",
                        sub.quantity
                    )));
                }
            }
        }
        let purpose = if sub.market && sub.parent.is_none() {
            "sizing"
        } else {
            "order"
        };
        if let Some(reason) = validation::Validation::new(&a).error(symbol, Some(&quote), purpose) {
            return Err(blocked("COMMON.MARKET_DATA.UNAVAILABLE", reason));
        }
        if a.descriptor()["check_orders"] == true {
            ledger.lock().require_order_session(Some(&run.key))?;
            let current = a.quotes.lock().unwrap().get(symbol);
            if let Some(reason) =
                validation::Validation::new(&a).error(symbol, current.as_ref(), "order")
            {
                return Err(blocked("COMMON.MARKET_DATA.UNAVAILABLE", reason));
            }
            let q = current.unwrap();
            if !sub.market
                && !validation::price_in_bounds(
                    sub.price,
                    request.tick,
                    q.lower_limit_price,
                    q.upper_limit_price,
                )
            {
                return Err(Error::invalid("委托价格不符合最小变价单位或涨跌停范围"));
            }
        }
        ledger.lock().sending(symbol, cmd.ticket)?;
        if !id.is_empty() {
            let key = (symbol.clone(), id.to_owned());
            if !ledger.lock().submit(key.clone(), sub.quantity, multiplier) {
                return Err(Error::invalid("报单编号重复或补单额度不足"));
            }
            registered = Some(key);
        }
        charge.confirm()?;
        sent = true;
        Ok(())
    };
    let mut send = || b.send(&run.session, &request, &mut before);
    let result = if let Some(r) = ledger.replay() {
        let fields = json!({"operation":"place_order","symbol":symbol,"quantity":sub.quantity,"price":sub.price,"direction":side,"order_type":kind});
        r.command(Some(&run.key), fields, send, |fields, row| {
            fields["order_id"] = json!(row.0 .1)
        })
    } else {
        send()
    };
    let result = result.and_then(|mut row| {
        if registered.as_ref().is_some_and(|key| *key != row.0) {
            return Err(Error::invalid("报单回执编号不一致"));
        }
        let id = row.0 .1.clone();
        row.2.conversion = conversion;
        let before = ledger.cursor();
        let snapshot = ledger.replay().map(|r| (r, row.clone().into()));
        ledger
            .lock()
            .submitted(symbol, ticket, row, a.clock.now())?;
        if let Some((r, row)) = snapshot {
            r.capture_order(&ledger.lock(), &row, "submitted");
        }
        ledger.finish(before)?;
        Ok(id)
    });
    let failure = if let Err(e) = &result {
        let blocked = !sent || e.details["order_rejected"] == true;
        if let Some(key) = registered {
            if blocked {
                ledger.lock().not_sent(key);
            } else {
                ledger.lock().invalidate();
                a.changed("BALANCE");
            }
        }
        let failure = ledger.lock().fail_send(symbol, cmd.ticket, blocked);
        let outcome = if matches!(failure, Ok(false)) {
            "blocked"
        } else {
            "unknown"
        };
        ledger.lock().record_failure((
            crate::runtime::id(),
            "place_order".into(),
            outcome.into(),
            symbol.clone(),
            None,
            e.message.clone(),
            a.clock.now(),
        ));
        a.changed("FAILURE");
        failure.map(drop)
    } else {
        Ok(())
    };
    ledger.lock().end_send(symbol, session.as_deref());
    a.orders_changed();
    charge.finish(result.as_ref().err(), result.as_ref().ok().cloned())?;
    failure?;
    let id = result?;
    let context = json!({"trigger_source":run.inputs.trigger,"account_id":run.inputs.account_id,"algorithm":algorithm,"symbol":symbol});
    ledger.record_metadata(
        (symbol.clone(), id.clone()),
        OrderMetadata {
            execution_id: Some(run.key.clone()),
            intent_id: Some(format!("{}:{}", run.key, sub.intent)),
            parent_order_id: sub.parent.as_ref().map(|p| p.0.clone()),
            position_side: sub.side.map(String::from),
            context: (symbol.clone(), context.to_string()),
        },
    )?;
    a.changed("ORDER");
    Ok(id)
}
