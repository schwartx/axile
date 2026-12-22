//! 逐条处理原生引擎发出的命令。调用 SDK 期间释放账本借用。
use crate::runtime::broker::query;
use super::{
    driver::Run,
    assets::PyAssets,
    engine::PyCommand,
    planning::ErrorRow,
    orders, planning, Ledger,
};
use axile_accounting::{
    engine::{Action, Cancellation, Cleanup, Command, Reply, Sweep},
    resident::Key,
};
use pyo3::{
    exceptions::{PyMemoryError, PyRuntimeError},
    prelude::*,
    types::PyDict,
};
use std::{collections::HashMap, sync::Arc};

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

pub(super) fn perform(slf: &Bound<'_, Run>, cmd: &Arc<Command>) -> PyResult<Reply> {
    let py = slf.py();
    let run = slf.get();
    let owner = run.owner.bind(py);
    let action = &cmd.action;
    let mut reply = Reply::default();
    match action {
        Action::Plan(_) => return planning::plan(py, run, cmd),
        Action::Subscribe(symbols) => {
            let quotes = owner.getattr("broker")?.call_method1("subscribe_quotes", (symbols,))?
                .cast_into::<PyDict>()?;
            for symbol in symbols {
                let initial = quotes.get_item(symbol)?.unwrap_or_else(|| py.None().into_bound(py)).extract()?;
                let mut strategies = run.strategies.lock().unwrap();
                let strategy = strategies.get_mut(symbol)
                    .ok_or_else(|| pyo3::exceptions::PyKeyError::new_err(symbol.clone()))?;
                strategy.initial = initial;
            }
        }
        Action::Submit(sub) => reply.id = Some(orders::submit(slf, cmd, sub)?),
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
            run.checkpoint()?;
            owner.getattr("broker")?.call_method0("check_orders")?;
        }
        Action::Exercise(..) | Action::QueryExercise(_) => {
            let symbol = &cmd.symbol;
            let record = if let Action::Exercise(action, qty, _) = action {
                let authorize = py
                    .import("functools")?
                    .call_method1("partial", (slf.getattr("authorize_exercise")?, PyCommand(cmd.clone())))?;
                owner.getattr("broker")?
                    .call_method1("exercise", (symbol, action, *qty, authorize))?
            } else if let Action::QueryExercise(id) = action {
                owner
                    .getattr("broker")?
                    .call_method1("get_option_action_status", (id,))?
            } else {
                unreachable!()
            };
            if !record.is_none() {
                reply.id = Some(record.getattr("order_ref")?.extract()?);
                reply.exercise_status = Some(record.getattr("status")?.getattr("value")?.extract()?);
                let data = PyDict::new(py);
                data.set_item("order_ref", &reply.id)?;
                data.set_item("final_status", &reply.exercise_status)?;
                let memory = run.strategies.lock().unwrap()[symbol].memory.clone_ref(py);
                memory.bind(py).set_item("option_action", data)?;
            }
        }
        Action::RefreshCash => refresh(py, run)?,
        Action::Stop(unconfirmed, rows) => return Err(stop(py, run, *unconfirmed, rows)?),
        Action::Launch => unreachable!(),
        _ => query(owner, action, Some(cmd.ticket))?,
    }
    Ok(reply)
}

fn refresh(py: Python<'_>, run: &Run) -> PyResult<()> {
    let owner = run.owner.bind(py);
    let issue = if !run.engine.ledger.lock().settled() {
        "委托与成交尚未核清，暂不可用整户持仓".to_string()
    } else {
        let kw = PyDict::new(py);
        kw.set_item("positions", "local")?;
        kw.set_item("execution", &run.key)?;
        match owner.getattr("broker")?
            .call_method("read_assets", (), Some(&kw))
            .and_then(|assets| PyAssets::settlement_snapshot(assets.extract()?, py))
        {
            Ok((snapshot, issue)) => {
                *run.snapshot.lock().unwrap() = snapshot;
                if let Some(msg) = issue {
                    return Err(execution_error(
                        py,
                        "COMMON.POSITION.UNCONFIRMED",
                        msg,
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
    let assets = PyAssets::unavailable(py)?;
    *run.snapshot.lock().unwrap() = Py::new(py, assets)?;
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
    let err = match run.checkpoint().map_err(PyErr::from) {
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
    let book = owner.getattr("ledger")?.cast_into::<Ledger>()?.try_borrow()?.clone();
    let mut sweep = Sweep::begin(&mut book.lock()).map_err(super::ledger::error)?;
    let result = (|| -> PyResult<()> {
        loop {
            let action = sweep.next(&book.lock(), false);
            let Some(action) = action else { break };
            let result = match &action {
                Action::Cancel(key, _) => orders::cancel(owner, key, None, None),
                action => query(owner, action, None).map(|_| true),
            };
            let issue = match result {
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
            sweep.respond(issue.map(planning::failure));
        }
        Ok(())
    })();
    let pending = sweep.pending(&book.lock());
    let deltas = book.lock().cancel_deltas();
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
