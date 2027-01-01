//! Broker commands execute on the worker that owns the quota reservation.
//! Neither foreign calls nor synchronous reports run under a Python borrow.
use super::{
    driver::{Response, Run},
    pricing,
};
use crate::runtime::trace::observe;
use crate::runtime::{
    broker::Placement,
    price::{validation, PriceData},
    quota::charge::Meter,
    Account, Error, Result,
};
use axile_accounting::{
    assets,
    engine::{Action, Cleanup, Command, Failure, Reply, Submission},
};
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
                if let Some(exit) = &run.exit {
                    let a = b.account()?;
                    a.current()?;
                    exit.check(&a)?;
                }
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
            if !b.state()?.connected || !run.engine.ledger.lock().portfolio_idle(false) {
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
    across_breaks: bool,
    cmd: &Command,
    sub: &Submission,
    a: &Account,
) -> Result<()> {
    let symbol = &cmd.symbol;
    run.checkpoint()?;
    if !super::planning::allows(
        &run.inputs.deadlines,
        symbol,
        run.control.clock.shanghai(),
        across_breaks,
    ) {
        return Err(Error::blocked(
            axile_accounting::conclusion::CLOSED,
            axile_accounting::conclusion::CLOSED_MESSAGE,
        ));
    }
    if run.exit.is_none()
        && a.market_schedule == axile_accounting::market::MarketSchedule::CnStock
        && !sub.buy
    {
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
    authorize(run, cmd, None).map(drop)
}

fn submit(run: &Run, cmd: &Command, sub: &Submission) -> Result<String> {
    let b = &run.broker;
    let symbol = &cmd.symbol;
    let a = b.account()?;
    let (conversion, instrument, algorithm, tick, across_breaks) = {
        let strategies = run.strategies.lock().unwrap();
        let s = &strategies[symbol];
        (
            s.conversion.as_deref().cloned(),
            s.instrument.clone(),
            s.name.clone(),
            s.tick,
            s.across_breaks,
        )
    };
    let (contract, multiplier) = pricing::submission_contract(&a, sub, instrument.as_ref())?;
    let clock = &run.control.clock;
    let queued = clock.monotonic();
    let charge =
        Meter::new(&run.session).acquire("place_order", Some(symbol), None, Some(cmd.ticket))?;
    let tick = tick.unwrap_or_default();
    let admitted = clock.monotonic();
    let decision = a
        .plugins
        .feed(symbol)
        .and_then(|feed| {
            feed.lock()
                .unwrap()
                .decision(run.engine.owner, cmd.leg, sub.intent)
        })
        .ok_or_else(|| Error::blocked("COMMON.EXECUTION.CANCELLED", "发送请求已撤回"))?;

    let mut context = json!({"trigger_source":run.inputs.trigger,"account_id":run.inputs.account_id,"algorithm":algorithm,"symbol":symbol});
    // 只在报单窗口与清仓互斥，算法等待不占用账户。
    let (_guards, owner, intent) = if let Some(exit) = &run.exit {
        let slot = a.protection_slot()?;
        let gate = a
            .plugins
            .gate
            .try_read()
            .map_err(|_| Error::busy("正在交接委托"))?;
        exit.check(&a)?;
        b.check_portfolio_orders(Some(symbol))?;
        let owner = format!("exit:{}", run.key);
        context["conditional_group"] = json!(run.key);
        context["quantity"] = json!(sub.quantity);
        context["price"] = json!(sub.price);
        context["offset"] = json!(sub.offset);
        context["side"] = json!(if sub.buy { "buy_close" } else { "sell_close" });
        context["unit_cost"] = json!(0.);
        let key = a.reserve_exit(&run.key, &owner, exit, &context)?;
        (Some((slot, gate)), owner, key)
    } else {
        (None, run.key.clone(), format!("{}:{}", run.key, sub.intent))
    };
    let placement = Placement {
        decision: Some(&decision),
        journal: run.exit.is_some(),
        symbol,
        order: sub,
        ticket: cmd.ticket,
        instrument: &contract,
        tick,
        execution: &owner,
        intent,
        leg: std::num::NonZeroU64::new(cmd.leg),
        parent: sub.parent.as_ref().map(|p| p.0.as_str()),
        conversion,
        context,
    };
    let before = |id: &str, live: &PriceData| {
        // @trace 报单前流控及发送等待时间（秒）
        trace!(
            symbol,
            control_seconds = admitted - queued,
            send_wait_seconds = clock.monotonic() - admitted
        );
        check_order(run, across_breaks, cmd, sub, &a)?;
        let driver = run.engine.driver();
        let begin = |book: &mut axile_accounting::resident::Resident| {
            let _view = b.portfolio_orders(Some(symbol))?;
            driver
                .begin_send(book, &run.key, cmd, id, multiplier, clock.monotonic())
                .map_err(|f| Error::blocked(&f.code, f.message))
        };
        if let Some(exit) = &run.exit {
            a.current()?;
            exit.check(&a)?;
            a.authorize_exit(&run.key, exit, sub, live, begin)
        } else {
            begin(&mut a.ledger.lock())
        }
    };
    a.place_order(b, charge, placement, before)
}
