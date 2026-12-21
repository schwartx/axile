//! SDK 调用与额度一一绑定。确认回调可能在柜台线程执行，不能重新查找当前会话。
use super::risk::Quota;
use crate::runtime::{execution::executor::Executor, ledger};
use axile_accounting::engine::Command;
use pyo3::{
    exceptions::PyRuntimeError,
    prelude::*,
    types::{PyCFunction, PyDict},
};
use std::{cell::RefCell, sync::Arc};

pyo3::create_exception!(_trading, AccountControlBlockedError, PyRuntimeError);

thread_local! {
    static COMMAND: RefCell<Option<(String, Arc<Executor>, Arc<Command>)>> = const { RefCell::new(None) };
}

pub(in crate::runtime) fn with_command<T>(
    instance: &str,
    engine: &Arc<Executor>,
    cmd: &Arc<Command>,
    call: impl FnOnce() -> PyResult<T>,
) -> PyResult<T> {
    let old = COMMAND.replace(Some((instance.to_owned(), engine.clone(), cmd.clone())));
    let result = call();
    COMMAND.set(old);
    result
}

#[pyfunction]
pub(in crate::runtime) fn get_control_session<'py>(
    owner: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    if !owner.hasattr("risk")? {
        return owner.getattr("primary_quota");
    }
    owner.getattr("risk")?.getattr("primary")
}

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
    let guard = get_control_session(owner)?;
    if !guard.is_none() {
        return request(guard.cast::<Quota>()?, operation, call, symbol, ticket, metadata);
    }
    if !owner.hasattr("risk")? {
        let guard = Bound::new(
            py,
            Quota::standalone(py, owner.getattr("broker_type")?.extract()?)?,
        )?;
        return request(&guard, operation, call, symbol, ticket, metadata);
    }
    let lease = owner.getattr("risk")?.call_method0("background")?;
    let guard = lease.call_method0("__enter__")?;
    let result = request(guard.cast::<Quota>()?, operation, call, symbol, ticket, metadata);
    lease.call_method1("__exit__", (py.None(), py.None(), py.None()))?;
    result
}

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
    let counters = &quota.counters;
    let identity = &quota.identity;
    let id = &identity.instance_id;
    let fields = match metadata {
        Some(m) => m.copy()?,
        None => PyDict::new(py),
    };
    let order = fields
        .call_method1("pop", ("order_id", py.None()))?
        .extract::<Option<String>>()?;
    let scope = COMMAND.with_borrow(|scope| {
        scope
            .as_ref()
            .filter(|(session, _, _)| session == id)
            .map(|(_, engine, cmd)| (engine.clone(), cmd.clone()))
    });
    let validate = || match &scope {
        Some((engine, cmd)) => engine
            .authorize_request(cmd, id, operation, symbol, ticket, order.as_deref())
            .map_err(ledger::error),
        None if ticket.is_some() => Err(PyRuntimeError::new_err("缺少预留额度凭据")),
        None => Ok((None, false, None)),
    };
    let index = quota.acquire(py, operation, symbol, order.as_deref(), validate)?;
    let input = axile_storage::control_input(fields.as_any())?;
    let blocked =
        counters
            .lock()
            .unwrap()
            .control_fields(identity, index, input.as_object().unwrap())?;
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
        if let Some(session) = quota.session() {
            let payload = counters.lock().unwrap().control_mirror(identity, index)?;
            py.detach(|| session.stream.confirm(payload))?;
        }
        let (value, outcome) = match operation {
            "place_order" | "cancel_order" => {
                let io = guard.clone().unbind();
                let confirm =
                    PyCFunction::new_closure(py, None, None, move |args, _| -> PyResult<()> {
                        let quota = io.get();
                        let (ms, now) = quota.now(args.py())?;
                        quota.counters.lock().unwrap().confirm(&quota.identity.instance_id, index, ms, now)?;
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
