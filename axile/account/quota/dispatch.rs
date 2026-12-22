//! SDK 调用与额度一一绑定。确认回调可能在柜台线程执行，不能重新查找当前会话。
#[cfg(feature = "python")]
use super::risk::{AccountRisk, Quota};
use crate::runtime::execution::executor::Executor;
#[cfg(feature = "python")]
use crate::runtime::ledger;
use axile_accounting::engine::Command;
#[cfg(feature = "python")]
use pyo3::{
    exceptions::PyRuntimeError,
    prelude::*,
    types::{PyCFunction, PyDict},
};
use std::{cell::RefCell, sync::Arc};

#[cfg(feature = "python")]
pyo3::create_exception!(_trading, AccountControlBlockedError, PyRuntimeError);

thread_local! {
    static COMMAND: RefCell<Option<(String, Arc<Executor>, Arc<Command>)>> = const { RefCell::new(None) };
}

pub(in crate::runtime) fn with_command<T>(
    instance: &str,
    engine: &Arc<Executor>,
    cmd: &Arc<Command>,
    call: impl FnOnce() -> T,
) -> T {
    let old = COMMAND.replace(Some((instance.to_owned(), engine.clone(), cmd.clone())));
    let result = call();
    COMMAND.set(old);
    result
}

pub(super) fn current_command(id: &str) -> Option<(Arc<Executor>, Arc<Command>)> {
    COMMAND.with_borrow(|scope| {
        scope
            .as_ref()
            .filter(|(session, _, _)| session == id)
            .map(|(_, engine, cmd)| (engine.clone(), cmd.clone()))
    })
}

#[cfg(feature = "python")]
#[pyfunction]
pub(in crate::runtime) fn get_control_session(
    owner: &Bound<'_, PyAny>,
) -> PyResult<Option<Py<Quota>>> {
    if !owner.hasattr("risk")? {
        return Ok(owner.getattr("primary_quota")?.extract()?);
    }
    let account = owner
        .getattr("risk")?
        .cast::<AccountRisk>()?
        .get()
        .account()?;
    Quota::primary(owner.py(), &account)
}

#[cfg(feature = "python")]
#[pyfunction]
#[pyo3(signature=(owner,operation,call,*,symbol=None,ticket=None,metadata=None))]
pub(in crate::runtime) fn dispatch<'py>(
    owner: &Bound<'py, PyAny>,
    operation: &str,
    call: &Bound<'py, PyAny>,
    symbol: Option<&str>,
    ticket: Option<u64>,
    metadata: Option<&Bound<'py, PyDict>>,
) -> PyResult<Bound<'py, PyAny>> {
    let py = owner.py();
    let send =
        |quota: &Bound<'py, Quota>| request(quota, operation, call, symbol, ticket, metadata);
    if let Some(guard) = get_control_session(owner)? {
        return send(guard.bind(py));
    }
    if !owner.hasattr("risk")? {
        let guard = Quota::standalone(owner.getattr("broker_type")?.extract()?)?;
        return send(&Bound::new(py, guard)?);
    }
    let account = owner
        .getattr("risk")?
        .cast::<AccountRisk>()?
        .get()
        .account()?;
    let session = py.detach(|| account.risk.lease(&account, false))?;
    let result = Bound::new(
        py,
        Quota {
            session: session.clone(),
            check: None,
        },
    )
    .and_then(|q| send(&q));
    py.detach(|| account.risk.release_lease(&account, session, false))?;
    result
}

#[cfg(feature = "python")]
pub(crate) fn request<'py>(
    guard: &Bound<'py, Quota>,
    operation: &str,
    call: &Bound<'py, PyAny>,
    symbol: Option<&str>,
    ticket: Option<u64>,
    metadata: Option<&Bound<'py, PyDict>>,
) -> PyResult<Bound<'py, PyAny>> {
    let py = guard.py();
    let quota = guard.get();
    let counters = &quota.session.risk;
    let identity = &quota.session.identity;
    let id = &identity.instance_id;
    let fields = match metadata {
        Some(m) => m.copy()?,
        None => PyDict::new(py),
    };
    let order = fields
        .call_method1("pop", ("order_id", py.None()))?
        .extract::<Option<String>>()?;
    let scope = current_command(id);
    let validate = || match &scope {
        Some((engine, cmd)) => engine
            .authorize_request(cmd, id, operation, symbol, ticket, order.as_deref())
            .map_err(ledger::error),
        None if ticket.is_some() => Err(PyRuntimeError::new_err("缺少预留额度凭据")),
        None => Ok((None, false, None)),
    };
    let index = quota.acquire(py, operation, symbol, order.as_deref(), validate)?;
    let mut input = super::counters::MetadataFields::new();
    if !fields.is_empty() {
        let serde_json::Value::Object(values) = axile_storage::control_input(fields.as_any())?
        else {
            unreachable!("metadata is a Python dict")
        };
        for (key, value) in values {
            if !matches!(
                key.as_str(),
                "account_control_hit" | "account_control_wait_hits" | "quota_warning"
            ) {
                input.insert(key, value.into());
            }
        }
    }
    let blocked = counters
        .lock()
        .unwrap()
        .control_fields(identity, index, input)?;
    if let Some(message) = blocked {
        let err = AccountControlBlockedError::new_err(message.clone());
        let exc = err.value(py);
        exc.setattr("account_id", identity.account_id)?;
        exc.setattr("execution_id", identity.execution_id.as_deref())?;
        exc.setattr("broker_type", &identity.broker_type)?;
        exc.setattr("operation", operation)?;
        exc.setattr("symbol", symbol)?;
        exc.setattr("execution_error", message)?;
        return Err(err);
    }
    let result = (|| {
        if let Some(session) = &quota.session.account {
            let payload = counters.lock().unwrap().control_mirror(identity, index)?;
            session.stream.publish(payload);
        }
        let (value, outcome) = match operation {
            "place_order" | "cancel_order" => {
                let io = guard.clone().unbind();
                let confirm =
                    PyCFunction::new_closure(py, None, None, move |_, _| -> PyResult<()> {
                        let s = &io.get().session;
                        s.risk.lock().unwrap().confirm(
                            &s.identity.instance_id,
                            index,
                            s.clock.ms(),
                            s.clock.monotonic(),
                        )?;
                        Ok(())
                    })?;
                (call.call1((confirm,))?, "submitted")
            }
            "query_order" | "query_trades" | "query_account" | "query_positions" => {
                (call.call0()?, "fetched")
            }
            _ => (call.call0()?, "accepted"),
        };
        let order = if operation == "place_order" && !value.is_none() {
            Some(value.getattr("order_id")?.extract()?)
        } else {
            None
        };
        counters
            .lock()
            .unwrap()
            .finish(id, index, outcome.into(), order, None)?;
        Ok::<_, PyErr>(value)
    })();
    if let Err(err) = &result {
        let limit = err.value(py).getattr("rate_limit_observation").ok();
        let limit = limit.as_ref().map(|v| v.extract()).transpose()?.flatten();
        counters
            .lock()
            .unwrap()
            .finish(id, index, "downstream_error".into(), None, limit)?;
    }
    result
}
