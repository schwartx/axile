//! Broker commands execute on the worker that owns the quota reservation.
//! Neither foreign calls nor synchronous reports run under a Python borrow.
use super::{
    driver::{Response, Run},
    pricing,
};
use crate::runtime::trace::observe;
use crate::runtime::{
    price::{validation, PriceData},
    quota::charge::Meter,
    Account, Error, Result,
};
use axile_accounting::{
    assets,
    engine::{Action, Cleanup, Command, Failure, Reply, Submission},
    session::OrderMetadata,
};
use axile_broker_abi::{AxOrderRequest, AxStr as S};
use serde_json::{json, Value};

fn authorize(run: &Run, cmd: &Command, valuable: Option<bool>) -> Result<bool> {
    let _trace = observe(run.engine.trace_leg(cmd.leg));
    let clock = &run.control.clock;
    run.engine
        .authorize(&run.key, cmd, clock.monotonic(), clock.ms(), valuable)
        .map_err(|f| {
            let mut e = Error::blocked(&f.code, f.message);
            e.details["retry_after"] = json!(f.retry_after);
            e
        })
}

pub(super) fn perform(run: &Run, cmd: &Command) -> Response {
    let _trace = observe(run.engine.trace_leg(cmd.leg));
    let result = execute(run, cmd);
    if let Err(e) = &result {
        // @trace 本次执行指令未完成
        trace!(cmd.ticket, reason = e.reason(), e.code);
    }
    match result {
        Ok(reply) => Response::Success(reply),
        Err(e) if e.details["requires_session_recovery"] == true => Response::Fatal(e),
        Err(e) => {
            let f = Failure::from(&e);
            Response::Failed(e, f)
        }
    }
}

fn execute(run: &Run, cmd: &Command) -> Result<Reply> {
    let b = &run.broker;
    let mut reply = Reply::default();
    let ticket = Some(cmd.ticket);
    match &cmd.action {
        Action::Subscribe(symbols) => {
            b.account()?.set_execution_symbols(symbols)?;
            let mut strategies = run.strategies.lock().unwrap();
            for symbol in symbols {
                let strategy = strategies
                    .get_mut(symbol)
                    .ok_or_else(|| Error::internal("未规划的订阅"))?;
                strategy.initial = run.engine.quotes.get(symbol);
            }
        }
        Action::Submit(sub) => {
            // @trace 准备发送委托
            trace!(
                cmd.symbol,
                cmd.ticket,
                sub.intent,
                sub.buy,
                sub.market,
                sub.quantity,
                sub.price,
                sub.offset
            );
            reply.id = Some(submit(run, cmd, sub)?);
        }
        Action::Cancel(key, _) | Action::Cleanup(Cleanup::Cancel(key)) => {
            let reserved = matches!(cmd.action, Action::Cancel(..));
            let (_, order) = key;
            trace!(cmd.ticket, order, reserved);
            if reserved && !authorize(run, cmd, None)? {
                return Ok(reply);
            }
            let mut before = || {
                if reserved && !authorize(run, cmd, None)? {
                    return Err(Error::blocked(
                        "COMMON.EXECUTION.CANCELLED",
                        "原单已终态，无需撤销",
                    ));
                }
                Ok(())
            };
            b.cancel_order(key, None, reserved.then_some(cmd.ticket), &mut before)?;
        }
        Action::CheckOrders => {
            run.checkpoint()?;
            if !b.state()?.connected || !run.engine.ledger.lock().orders_idle(false) {
                return Err(Error::unavailable("规划后出现未决委托或成交，请重新执行"));
            }
        }
        Action::Exercise(..) | Action::QueryExercise(_) => {
            let result = exercise(run, cmd)?;
            let id = result["order_ref"]
                .as_str()
                .filter(|s| !s.is_empty())
                .ok_or_else(|| Error::invalid("行权回报缺少编号"))?;
            if matches!(&cmd.action, Action::QueryExercise(expected) if expected != id) {
                return Err(Error::invalid("行权回报编号不匹配"));
            }
            let status = result["status"]
                .as_str()
                .ok_or_else(|| Error::invalid("行权回报缺少状态"))?;
            run.strategies
                .lock()
                .unwrap()
                .get_mut(&cmd.symbol)
                .unwrap()
                .option = Some((id.to_owned(), status.to_owned()));
            reply.id = Some(id.to_owned());
            reply.exercise_status = Some(status.to_owned());
        }
        Action::RefreshCash => refresh(run)?,
        Action::QueryOrders => b.refresh_orders(None, ticket)?,
        Action::Reconcile(key) => b.reconcile_order(key, ticket)?,
        Action::Trades(key) => b.repair_order_trades(key, ticket)?,
        Action::Cleanup(Cleanup::Query(s)) => b.refresh_orders(Some(s), None)?,
        Action::Cleanup(Cleanup::Reconcile(key)) => b.reconcile_order(key, None)?,
        Action::Plan(rows) => return super::planning::plan(run, rows),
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

fn refresh(run: &Run) -> Result<()> {
    let b = &run.broker;
    let ledger = &run.engine.ledger;
    if !ledger.lock().settled() {
        // @trace 委托与成交尚未核清，未刷新资金
        trace!();
        return Err(Error::blocked(
            "COMMON.POSITION.UNCONFIRMED",
            "委托与成交尚未核清，暂不可用整户持仓",
        ));
    }
    let row = b.assets(Some(&run.key), true).map_err(|e| {
        // @trace 刷新可用资金失败
        trace!(e.code);
        if e.interrupts_execution() {
            e
        } else {
            Error::blocked("COMMON.POSITION.UNCONFIRMED", e.message)
        }
    })?;
    if !matches!(
        assets::settlement(&row.0, row.1.iter()),
        assets::Settlement::Confirmed
    ) {
        // @trace 刷新资金后仍无法确认最终持仓
        trace!();
        return Err(Error::blocked(
            "COMMON.POSITION.UNCONFIRMED",
            "最终持仓尚未确认",
        ));
    }
    Ok(())
}

fn current_quote(
    run: &Run,
    checks: &validation::Validation,
    symbol: &str,
    purpose: &str,
) -> Result<PriceData> {
    let quote = run.engine.quotes.get(symbol);
    if let Some(reason) = checks.error(symbol, quote.as_ref(), purpose) {
        return Err(Error::blocked(
            "COMMON.MARKET_DATA.UNAVAILABLE",
            format!("最新行情校验失败，{reason}"),
        ));
    }
    Ok(quote.unwrap())
}

fn exercise(run: &Run, cmd: &Command) -> Result<Value> {
    let b = &run.broker;
    let (action, qty) = match &cmd.action {
        Action::QueryExercise(id) => return Ok(b.query("query_exercise", json!(id))?.value),
        Action::Exercise(action, qty, _) => (action, *qty),
        _ => unreachable!(),
    };
    let symbol = &cmd.symbol;
    let (option, _) = run.strategies.lock().unwrap()[symbol]
        .instrument
        .clone()
        .ok_or_else(|| Error::invalid("缺少期权合约"))?;
    let op = match action.as_str() {
        "exercise" => "option_exercise",
        "abandon" => "option_abandon",
        "self_close" => "option_self_close",
        _ => return Err(Error::invalid("未知期权指令")),
    };
    run.checkpoint()?;
    if option.kind != "OPTION" {
        return Err(Error::invalid("期权指令只能使用期权合约"));
    }
    if cmd.requires_valuation() {
        if option.underlying.is_empty() {
            return Err(Error::invalid("缺少期权标的"));
        }
        b.account()?
            .extend_execution_symbols(&[symbol, &option.underlying])?;
    }
    let a = b.account()?;
    let charge = Meter::new(&run.session).acquire(op, Some(symbol), None, None)?;
    let mut reference = None;
    let mut before = |id: &str| {
        run.checkpoint()?;
        // 等待额度期间价格可能改变，发送前再按同一交易日的最新盘口判断。
        let valuable = if cmd.requires_valuation() {
            let checks = validation::Validation::new(&a);
            current_quote(run, &checks, symbol, "order")?;
            let underlying = current_quote(run, &checks, &option.underlying, "order")?;
            if underlying.exchange_id != option.exchange {
                return Err(Error::invalid("标的合约与期权交易所不符"));
            }
            let strike = option
                .strike
                .filter(|x| *x > 0.)
                .ok_or_else(|| Error::invalid("期权行权价无效"))?;
            let underlying = underlying.row.1;
            let valuable = match option.option_type.as_str() {
                "1" => underlying > strike,
                "2" => underlying < strike,
                _ => return Err(Error::invalid("未知期权类型")),
            };
            trace!(strike, underlying, valuable);
            Some(valuable)
        } else {
            None
        };
        authorize(run, cmd, valuable)?;
        {
            let book = a.ledger.lock();
            book.require_execution(Some(&run.key))?;
            book.check_submission(symbol)?;
            charge.confirm()?;
            a.ledger.invalidate_assets(book);
        }
        reference = Some(id.to_owned());
        a.balances_changed();
        Ok(())
    };
    let result = b
        .request(
            "exercise",
            &json!({"symbol":symbol,"action":action,"volume":qty,"exchange":option.exchange}),
            Some(&run.session),
            Some(&mut before),
        )
        .map(|response| response.value);
    charge.finish(result.as_ref().err(), reference)?;
    result
}

fn check_order(
    run: &Run,
    cmd: &Command,
    sub: &Submission,
    a: &Account,
    tick: f64,
) -> Result<Option<(crate::runtime::resident::Permit, bool)>> {
    let symbol = &cmd.symbol;
    run.checkpoint()?;
    if !super::planning::allows(
        &run.inputs.deadlines,
        symbol,
        run.control.clock.time_us() as f64 / 1e6,
    ) {
        return Err(Error::blocked(
            axile_accounting::conclusion::CLOSED,
            axile_accounting::conclusion::CLOSED_MESSAGE,
        ));
    }
    let validation = validation::Validation::new(a);
    if validation.stock {
        if sub.market && a.stock_auction() {
            return Err(Error::blocked(
                axile_accounting::conclusion::CLOSED,
                "集合竞价仅允许限价委托",
            ));
        }
        if !sub.buy {
            let available = a
                .ledger
                .lock()
                .execution_position(symbol, Some(&run.key))?
                .ok_or_else(|| Error::unavailable("卖平前持仓未核清，请重新查询可平数量"))?
                .3;
            trace!(available, sub.quantity);
            if available + 1e-9 < sub.quantity {
                return Err(Error::invalid(format!(
                    "{symbol} 卖出数量 {} 超过可卖数量 {available}",
                    sub.quantity
                )));
            }
        }
    }
    let (quote, guard) = run
        .broker
        .host
        .streams
        .decision(symbol, cmd.leg, sub.intent)
        .ok_or_else(|| Error::blocked("COMMON.EXECUTION.CANCELLED", "发送请求已撤回"))?;
    let purpose = if sub.market && sub.parent.is_none() {
        "sizing"
    } else {
        "order"
    };
    if let Some(reason) = validation.error(symbol, Some(&quote), purpose) {
        return Err(Error::blocked(
            "COMMON.MARKET_DATA.UNAVAILABLE",
            format!("发送前决策报价校验失败，{reason}"),
        ));
    }
    // 决策时的报价不能代替排队后的盘口，断流清空行情后尤其如此。
    let limits = a.plugin.manifest["daily_limits"] == true;
    let live = current_quote(
        run,
        &validation,
        symbol,
        if limits { "order" } else { purpose },
    )?;
    if limits && !sub.market {
        let valid = validation::price_in_bounds(
            sub.price,
            tick,
            live.lower_limit_price,
            live.upper_limit_price,
        );
        if !valid {
            return Err(Error::invalid("委托价格不符合最小变价单位或涨跌停范围"));
        }
    }
    authorize(run, cmd, None)?;
    Ok(guard)
}

fn submit(run: &Run, cmd: &Command, sub: &Submission) -> Result<String> {
    let b = &run.broker;
    let symbol = &cmd.symbol;
    let a = b.account()?;
    let ledger = &a.ledger;
    let (conversion, instrument, algorithm, tick, reduction_id) = {
        let strategies = run.strategies.lock().unwrap();
        let s = &strategies[symbol];
        (
            s.conversion.as_deref().cloned(),
            s.instrument.clone(),
            s.name.clone(),
            s.tick,
            s.reduction_id.clone(),
        )
    };
    let (contract, multiplier) = if let Some((row, cap)) = &instrument {
        let now = a.clock.shanghai();
        if !row.current(&now.format("%Y%m%d").to_string())
            || (a.plugin.manifest["daily_limits"] == true
                && row.limits_day != crate::runtime::schedule::trading_day(now)?)
        {
            return Err(Error::invalid("合约资料已过期，请重新生成计划"));
        }
        let (min, max) = row.bounds(sub.market, sub.offset == "open");
        trace!(sub.quantity, sub.market, min, max, cap);
        pricing::check_volume((min, max), sub.quantity, *cap)?;
        (row.key(), Some(row.multiplier))
    } else {
        (String::new(), None)
    };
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
    let clock = &run.control.clock;
    let queued = clock.monotonic();
    let charge = Meter::new(&run.session).acquire("place_order", Some(symbol), None, ticket)?;
    let group = b
        .host
        .streams
        .protection(symbol, cmd.leg, sub.intent)
        .map(|plan| {
            a.attach(
                plan,
                &run.key,
                &algorithm,
                symbol,
                tick.ok_or_else(|| Error::invalid("缺少保护价格最小单位"))?,
                sub,
            )
        })
        .transpose()?;
    let admitted = clock.monotonic();
    let mut authorized = false;
    let mut before = |id: &str| {
        // @trace 报单前流控及发送等待时间（秒）
        trace!(
            symbol,
            control_seconds = admitted - queued,
            send_wait_seconds = clock.monotonic() - admitted
        );
        let guard = check_order(run, cmd, sub, &a, request.tick)?;
        a.authorize_parent(
            &run.key,
            symbol,
            run.inputs.trigger == "empty_positions",
            group.as_deref(),
            id,
        )?;
        {
            let driver = run.engine.driver();
            let mut book = ledger.lock();
            let mut begin = || {
                driver
                    .begin_send(&mut book, &run.key, cmd, id, multiplier, clock.monotonic())
                    .map_err(|f| Error::blocked(&f.code, f.message))
            };
            if let Some((permit, opening)) = guard {
                permit.with_authority(symbol, opening, begin)?;
            } else {
                begin()?;
            }
        }
        charge.confirm()?;
        authorized = true;
        Ok(())
    };
    let mut send = || b.send(&run.session, &request, &mut before);
    let result = if let Some(r) = ledger.replay() {
        let fields = json!({"operation":"place_order","symbol":symbol,"quantity":sub.quantity,"price":sub.price,"direction":side,"order_type":kind});
        r.command(Some(&run.key), fields, send, |fields, receipt| {
            fields["order_id"] = json!(receipt.key.1)
        })
    } else {
        send()
    };
    let (mut book, cursor) = ledger.begin_report();
    let result = result.and_then(|mut receipt| -> Result<String> {
        let key = receipt.key.clone();
        receipt.info.conversion = conversion;
        book.submitted(symbol, ticket, receipt, a.clock.now())?;
        let mut context = json!({"trigger_source":run.inputs.trigger,"account_id":run.inputs.account_id,"algorithm":algorithm,"symbol":symbol});
        if let Some(id) = reduction_id {
            context["reduction_id"] = json!(id);
        }
        book.remember_metadata(key.clone(), OrderMetadata {
            leg: std::num::NonZeroU64::new(cmd.leg),
            execution_id: Some(run.key.clone()),
            intent_id: Some(format!("{}:{}", run.key, sub.intent)),
            parent_order_id: sub.parent.as_ref().map(|p| p.0.clone()),
            position_side: sub.side.map(String::from),
            context: (symbol.clone(), context.to_string()),
        });
        if let Some(r) = ledger.replay() {
            r.capture_order(&book, &key, None, "submitted");
        }
        Ok(key.1)
    });
    let failure = if let Err(e) = &result {
        let rejected = e.details["order_rejected"] == true;
        let failure = book.fail_send(symbol, cmd.ticket, !authorized || rejected);
        // 即使同步拒单，账本已有相冲突的回报时仍需核对。
        let outcome = match &failure {
            Ok(false) if !authorized => "blocked",
            Ok(false) if rejected => "rejected",
            _ => "unknown",
        };
        book.record_failure((
            crate::runtime::id(),
            "place_order".into(),
            outcome.into(),
            symbol.clone(),
            None,
            e.message.clone(),
            a.clock.now(),
        ));
        failure
    } else {
        Ok(false)
    };
    let recorded = ledger.finish_report(book, cursor);
    a.orders_changed();
    // 柜台回执已经入账。写入失败不能再次撤销发送占用。
    let charged = charge.finish(result.as_ref().err(), result.as_ref().ok().cloned());
    if let Some(group) = group {
        a.parent_receipt(&group, &result, !matches!(failure, Ok(false)))?;
    }
    recorded?;
    charged?;
    failure?;
    result
}
