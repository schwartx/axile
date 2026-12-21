//! 逐条处理原生引擎发出的命令。调用 SDK 期间释放账本借用。
use super::{
    driver::Run,
    engine::{Answer, ErrorRow, PyCommand},
    executor::PySweep,
    orders, planning, PyLedger,
};
use axile_accounting::{
    engine::{Action, Cancellation, Cleanup},
    resident::Key,
};
use pyo3::{
    exceptions::{PyMemoryError, PyRuntimeError},
    prelude::*,
    types::PyDict,
};
use std::collections::HashMap;

pub(super) fn truth(exc: &Bound<'_, PyAny>, name: &str) -> bool {
    exc.getattr(name)
        .is_ok_and(|v| v.is_truthy().unwrap_or(false))
}
pub(super) fn rejected(exc: &Bound<'_, PyAny>) -> bool {
    exc.getattr("return_code").is_ok_and(|v| !v.is_none()) || truth(exc, "order_rejected")
}
pub(super) fn execution_error(
    py: Python<'_>,
    code: &str,
    message: &str,
    blocked: bool,
) -> PyResult<PyErr> {
    let value = py
        .import("axile.algorithms.core.context")?
        .call_method1("ExecutionError", (code, message, blocked))?;
    if code == axile_accounting::conclusion::CLOSED {
        value.setattr("execution_error", message)?;
    }
    Ok(PyErr::from_value(value))
}
fn fatal(py: Python<'_>, err: &PyErr) -> PyResult<bool> {
    Ok(err.is_instance_of::<PyMemoryError>(py)
        || truth(err.value(py), "requires_session_recovery")
        || err.matches(
            py,
            py.import("axile.shared.termination")?
                .getattr("ExecutionTerminated")?,
        )?)
}
pub(super) fn failure(py: Python<'_>, err: &PyErr) -> PyResult<ErrorRow> {
    let exc = err.value(py);
    let message = exc.str()?.to_str()?.to_owned();
    if err.matches(
        py,
        py.import("axile.algorithms.core.context")?
            .getattr("ExecutionError")?,
    )? {
        return Ok((
            exc.getattr("code")?.extract()?,
            message,
            truth(exc, "blocked"),
            exc.getattr("retry_after")?.extract()?,
        ));
    }
    if err.is_instance_of::<super::ledger::CommandError>(py) {
        let args = exc.getattr("args")?;
        return Ok((
            args.get_item(1)?.extract()?,
            args.get_item(0)?.extract()?,
            true,
            args.get_item(2)?.extract()?,
        ));
    }
    if err.is_instance_of::<orders::CancelNotAllowedError>(py) {
        return Ok(("COMMON.CANCEL.RESTRICTED".into(), message, true, None));
    }
    if err.is_instance_of::<super::dispatch::AccountControlBlockedError>(py) {
        return Ok(("COMMON.ACCOUNT_CONTROL.BLOCKED".into(), message, true, None));
    }
    if err.matches(py, py.import("asyncio")?.getattr("CancelledError")?)? {
        return Ok((
            "COMMON.EXECUTION.CANCELLED".into(),
            "策略协程已取消".into(),
            false,
            None,
        ));
    }
    if err.matches(
        py,
        py.import("axile.shared.market_data_validation")?
            .getattr("MarketDataUnavailableError")?,
    )? {
        return Ok((exc.getattr("reason_code")?.extract()?, message, true, None));
    }
    let format = py
        .import("axile.algorithms.exceptions")?
        .getattr("execution_error_message")?;
    let (code, detail) = if rejected(exc) {
        ("COMMON.ORDER.REJECTED", format.call1((exc, "报单"))?)
    } else {
        ("COMMON.EXECUTION.ERROR", format.call1((exc,))?)
    };
    Ok((code.into(), detail.extract()?, false, None))
}

pub(super) fn perform(slf: &Bound<'_, Run>, cmd: &Bound<'_, PyCommand>) -> PyResult<Answer> {
    let py = slf.py();
    let run = slf.get();
    let owner = run.owner.bind(py);
    let action = &cmd.get().0.action;
    let mut reply = Answer::default();
    match action {
        Action::Plan(_) => return planning::plan(py, run, cmd.get()),
        Action::Subscribe(symbols) => {
            owner
                .getattr("services")?
                .call_method1("progress", (&run.key, "executing"))?;
            let quotes = owner.call_method1("subscribe", (symbols.clone(),))?;
            for symbol in symbols {
                run.strategy(py, symbol)?
                    .set_item("initial", quotes.call_method1("get", (symbol,))?)?;
            }
        }
        Action::Submit(sub) => reply.1 = Some(orders::submit(slf, cmd, sub)?),
        Action::Cancel(key, _) | Action::Cleanup(Cleanup::Cancel(key)) => {
            if !orders::cancel(owner, key, None, Some((slf, cmd)))? {
                return Err(execution_error(
                    py,
                    "COMMON.CANCEL.FAILED",
                    "撤单失败，订单终态尚未确认",
                    false,
                )?);
            }
        }
        Action::CheckOrders => {
            run.checkpoint(py)?;
            if !py
                .import("axile.brokers.ctp.settlement")?
                .call_method1("orders_idle", (owner,))?
                .is_truthy()?
            {
                return Err(orders::ctp_error(
                    py,
                    "规划后出现未决委托或成交，请重新执行",
                )?);
            }
        }
        Action::Exercise(..) | Action::QueryExercise(_) => {
            let symbol = &cmd.get().0.symbol;
            let record = if let Action::Exercise(action, qty, _) = action {
                let authorize = py
                    .import("functools")?
                    .call_method1("partial", (slf.getattr("authorize_exercise")?, cmd))?;
                py.import("axile.brokers.orders")?
                    .call_method1("exercise", (owner, symbol, action, *qty, authorize))?
            } else if let Action::QueryExercise(id) = action {
                owner
                    .getattr("broker")?
                    .call_method1("get_option_action_status", (id,))?
            } else {
                unreachable!()
            };
            if !record.is_none() {
                reply.1 = Some(record.getattr("order_ref")?.extract()?);
                reply.4 = Some(record.getattr("status")?.getattr("value")?.extract()?);
                let data = PyDict::new(py);
                data.set_item("order_ref", &reply.1)?;
                data.set_item("final_status", &reply.4)?;
                run.strategy(py, symbol)?
                    .get_item("memory")?
                    .set_item("option_action", data)?;
            }
        }
        Action::RefreshCash => refresh(py, run)?,
        Action::Stop(unconfirmed, rows) => return Err(stop(py, run, *unconfirmed, rows)?),
        Action::Launch => unreachable!(),
        _ => query(owner, action, Some(cmd.get().0.ticket))?,
    }
    Ok(reply)
}

fn query(owner: &Bound<'_, PyAny>, action: &Action, ticket: Option<u64>) -> PyResult<()> {
    let py = owner.py();
    let queries = py.import("axile.shared.order_queries")?;
    let kw = PyDict::new(py);
    kw.set_item(
        if matches!(action, Action::Trades(_)) {
            "reservation"
        } else {
            "_reservation"
        },
        ticket,
    )?;
    match action {
        Action::QueryOrders => {
            queries.call_method("refresh_pending_orders", (owner, py.None()), Some(&kw))?
        }
        Action::Reconcile((s, id)) => {
            queries.call_method("reconcile_terminal_order", (owner, s, id), Some(&kw))?
        }
        Action::Trades((s, id)) => {
            queries.call_method("repair_order_trades", (owner, s, id), Some(&kw))?
        }
        Action::Cleanup(Cleanup::Query(s)) => {
            queries.call_method1("refresh_pending_orders", (owner, s))?
        }
        Action::Cleanup(Cleanup::Reconcile((s, id))) => {
            queries.call_method1("reconcile_terminal_order", (owner, s, id))?
        }
        _ => unreachable!(),
    };
    Ok(())
}

fn refresh(py: Python<'_>, run: &Run) -> PyResult<()> {
    let owner = run.owner.bind(py);
    let issue = if !run.book.bind(py).getattr("settled")?.is_truthy()? {
        "委托与成交尚未核清，暂不可用整户持仓".to_string()
    } else {
        let kw = PyDict::new(py);
        kw.set_item("positions", "local")?;
        kw.set_item("execution", &run.key)?;
        match owner
            .call_method("assets", (), Some(&kw))
            .and_then(|assets| assets.call_method0("settlement_snapshot"))
        {
            Ok(pair) => {
                run.inputs
                    .bind(py)
                    .set_item("snapshot", pair.get_item(0)?)?;
                if let Some(msg) = pair.get_item(1)?.extract::<Option<String>>()? {
                    return Err(execution_error(
                        py,
                        "COMMON.POSITION.UNCONFIRMED",
                        &msg,
                        true,
                    )?);
                }
                return Ok(());
            }
            Err(e) if fatal(py, &e)? => return Err(e),
            Err(e) => py
                .import("axile.algorithms.exceptions")?
                .call_method1("execution_error_message", (e.value(py), "最终持仓查询"))?
                .extract()?,
        }
    };
    let assets = py
        .import("axile.shared._native._trading")?
        .getattr("AccountAssets")?
        .call_method0("unavailable")?;
    run.inputs.bind(py).set_item("snapshot", assets)?;
    Err(execution_error(
        py,
        "COMMON.POSITION.UNCONFIRMED",
        &issue,
        true,
    )?)
}

fn stop(py: Python<'_>, run: &Run, unconfirmed: bool, rows: &[Cancellation]) -> PyResult<PyErr> {
    let terminated = py
        .import("axile.shared.termination")?
        .getattr("ExecutionTerminated")?;
    let err = match run.checkpoint(py) {
        Err(e) if e.matches(py, &terminated)? => e,
        Err(e) => return Err(e),
        Ok(()) => {
            let kw = PyDict::new(py);
            kw.set_item("mode", "graceful")?;
            kw.set_item("reason", "执行已到截止时间")?;
            kw.set_item("trigger", "timeout")?;
            PyErr::from_value(terminated.call((), Some(&kw))?)
        }
    };
    let exc = err.value(py);
    exc.setattr("cancel_unconfirmed", unconfirmed)?;
    exc.setattr(
        "cancel_attempted",
        rows.iter().any(|row| row.1 != "restricted"),
    )?;
    for ((symbol, id), status, reason, terminal, error) in rows {
        let key = format!("{symbol}:{id}");
        let outcome = PyDict::new(py);
        outcome.set_item("request_status", status)?;
        outcome.set_item("reason", reason)?;
        outcome.set_item("terminal", terminal)?;
        outcome.set_item("query_error", error)?;
        exc.getattr("cancel_outcomes")?.set_item(&key, outcome)?;
        if !terminal {
            exc.getattr("cancel_details")?
                .set_item(&key, error.as_ref().unwrap_or(reason))?;
        }
        if *status == "failed" {
            exc.getattr("cancel_failed_order_ids")?
                .call_method1("append", (id,))?;
        }
    }
    Ok(err)
}

#[pyfunction]
pub(super) fn cancel_all_orders(owner: &Bound<'_, PyAny>) -> PyResult<HashMap<Key, f64>> {
    let py = owner.py();
    query(owner, &Action::QueryOrders, None)?;
    let book = owner.getattr("ledger")?.cast_into::<PyLedger>()?;
    let mut sweep = PySweep::new(&mut *book.try_borrow_mut()?)?;
    let result = (|| -> PyResult<()> {
        let mut issue = None;
        loop {
            let cmd = sweep.advance(&*book.try_borrow()?, issue.take());
            let Some(cmd) = cmd else { break };
            let result = match &cmd.0.action {
                Action::Cancel(key, _) => orders::cancel(owner, key, None, None),
                action => query(owner, action, None).map(|_| true),
            };
            issue = match result {
                Ok(true) => None,
                Ok(false) => Some((
                    "COMMON.CANCEL.FAILED".into(),
                    "撤单失败，订单终态尚未确认".into(),
                    true,
                    None,
                )),
                Err(err) if fatal(py, &err)? => return Err(err),
                Err(err) => Some(failure(py, &err)?),
            };
        }
        Ok(())
    })();
    let (deltas, pending) = sweep.finish(&mut *book.try_borrow_mut()?);
    result?;
    if let Some((restricted, details)) = pending {
        let msg = format!("旧委托尚未确认结束，停止新增委托: {details}");
        let err = if restricted {
            orders::CancelNotAllowedError::new_err(msg.clone())
        } else {
            PyRuntimeError::new_err(msg.clone())
        };
        err.value(py).setattr("execution_error", msg)?;
        return Err(err);
    }
    Ok(deltas)
}
