//! SDK 调用与额度一一绑定。确认回调可能在柜台线程执行，不能重新查找当前会话。
use super::PyRisk;
use pyo3::{
    exceptions::PyRuntimeError,
    prelude::*,
    types::{PyCFunction, PyDict},
};
use std::cell::RefCell;

pyo3::create_exception!(_trading, AccountControlBlockedError, PyRuntimeError);

thread_local! {
    static COMMAND: RefCell<Option<(Py<PyAny>, Py<PyAny>)>> = const { RefCell::new(None) };
}

pub(super) fn with_command<T>(
    guard: &Bound<'_, PyAny>,
    engine: &Bound<'_, PyAny>,
    cmd: &Bound<'_, PyAny>,
    call: impl FnOnce() -> PyResult<T>,
) -> PyResult<T> {
    let check = guard.py().import("functools")?.call_method1(
        "partial",
        (
            engine.getattr("authorize_request")?,
            cmd,
            guard.getattr("instance_id")?,
        ),
    )?;
    let old = COMMAND.replace(Some((guard.clone().unbind(), check.unbind())));
    let result = call();
    COMMAND.set(old);
    result
}

#[pyfunction]
pub(super) fn get_control_session<'py>(owner: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyAny>> {
    if !owner.hasattr("risk")? {
        return owner.getattr("primary_quota");
    }
    owner.getattr("risk")?.getattr("primary")
}

#[pyfunction]
#[pyo3(signature=(owner,operation,call,*,symbol=None,ticket=None,metadata=None))]
pub(super) fn dispatch<'py>(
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
        return request(&guard, operation, call, symbol, ticket, metadata);
    }
    if !owner.hasattr("risk")? {
        let guard = Bound::new(
            py,
            Quota::standalone(py, owner.getattr("broker_type")?.extract()?)?,
        )?;
        return request(guard.as_any(), operation, call, symbol, ticket, metadata);
    }
    let lease = owner
        .getattr("risk")?
        .call_method1("background", (owner.getattr("config")?,))?;
    let guard = lease.call_method0("__enter__")?;
    let result = request(&guard, operation, call, symbol, ticket, metadata);
    lease.call_method1("__exit__", (py.None(), py.None(), py.None()))?;
    result
}

pub(crate) fn request<'py>(
    guard: &Bound<'py, PyAny>,
    operation: &str,
    call: &Bound<'py, PyAny>,
    symbol: Option<&str>,
    ticket: Option<u64>,
    metadata: Option<&Bound<'py, PyDict>>,
) -> PyResult<Bound<'py, PyAny>> {
    let py = guard.py();
    let risk = guard.getattr("risk")?.cast_into::<PyRisk>()?;
    let id = guard.getattr("instance_id")?.extract::<String>()?;
    let fields = match metadata {
        Some(m) => m.copy()?,
        None => PyDict::new(py),
    };
    let order = fields
        .call_method1("pop", ("order_id", py.None()))?
        .extract::<Option<String>>()?;
    let check = COMMAND.with_borrow(|scope| {
        scope
            .as_ref()
            .filter(|(g, _)| g.bind(py).is(guard))
            .map(|(_, check)| check.bind(py).clone())
    });
    let validate = match check {
        Some(check) => Some(py.import("functools")?.call_method1(
            "partial",
            (check, operation, symbol, ticket, order.as_deref()),
        )?),
        None if ticket.is_some() => return Err(PyRuntimeError::new_err("缺少预留额度凭据")),
        None => None,
    };
    let index = PyRisk::wait_control(
        &risk,
        guard,
        operation,
        symbol,
        order.as_deref(),
        validate.as_ref(),
    )?;
    if let Some(message) = risk
        .try_borrow_mut()?
        .control_fields(guard, index, &fields)?
    {
        let err = AccountControlBlockedError::new_err(message.clone());
        let exc = err.value(py);
        for key in ["account_id", "execution_id", "broker_type"] {
            exc.setattr(key, guard.getattr(key)?)?;
        }
        exc.setattr("operation", operation)?;
        exc.setattr("symbol", symbol)?;
        exc.setattr("execution_error", message)?;
        return Err(err);
    }
    let result = (|| {
        if let Ok(mirror) = guard.getattr("counter_mirror") {
            let payload = risk.try_borrow()?.control_mirror(guard, index)?;
            mirror.call1((payload,))?;
        }
        let (value, outcome) = match operation {
            "place_order" | "cancel_order" => {
                let io = guard.clone().unbind();
                let session = id.clone();
                let confirm =
                    PyCFunction::new_closure(py, None, None, move |args, _| -> PyResult<()> {
                        let io = io.bind(args.py());
                        let ms = io.call_method0("_now_ms")?.extract()?;
                        let now = io
                            .getattr("wait_clock")?
                            .call_method0("monotonic")?
                            .extract()?;
                        io.getattr("risk")?
                            .cast::<PyRisk>()?
                            .try_borrow_mut()?
                            .confirm(&session, index, ms, now)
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
        risk.try_borrow_mut()?
            .finish(&id, index, outcome.into(), order, None)?;
        Ok::<_, PyErr>(value)
    })();
    if let Err(err) = &result {
        let limit = err.value(py).getattr("rate_limit_observation").ok();
        let limit = limit.as_ref().map(|v| v.extract()).transpose()?.flatten();
        risk.try_borrow_mut()?
            .finish(&id, index, "downstream_error".into(), None, limit)?;
    }
    result
}

// 连接诊断独占内存额度，无持久化会话。
#[pyclass(frozen, get_all, module = "axile.shared._native._trading")]
pub(super) struct Quota {
    account_id: Option<u128>,
    execution_id: Option<String>,
    broker_type: String,
    instance_id: String,
    wait_clock: Py<PyAny>,
    risk: Py<PyRisk>,
    started_at_ms: i64,
    policy: Py<PyAny>,
}
#[pymethods]
impl Quota {
    #[new]
    #[pyo3(signature=(*,account_id,execution_id,broker_type,policy,wait_clock=None))]
    fn new(
        py: Python<'_>,
        account_id: Option<u128>,
        execution_id: Option<String>,
        broker_type: String,
        policy: Py<PyAny>,
        wait_clock: Option<Py<PyAny>>,
    ) -> PyResult<Self> {
        let wait_clock = match wait_clock {
            Some(c) => c,
            None => py
                .import("axile.algorithms.utils.clock")?
                .call_method0("get_default_clock")?
                .unbind(),
        };
        let started_at_ms =
            (wait_clock.call_method0(py, "time")?.extract::<f64>(py)? * 1000.) as i64;
        let risk = Bound::new(py, PyRisk::default())?;
        let instance_id = crate::runtime::id();
        PyRisk::open_control(
            &risk,
            instance_id.clone(),
            (account_id, broker_type.clone()),
            "algorithm".into(),
            policy.bind(py).call_method0("flow_input")?.extract()?,
            started_at_ms,
            None,
            None,
        )?;
        Ok(Self {
            account_id,
            execution_id,
            broker_type,
            instance_id,
            wait_clock,
            risk: risk.unbind(),
            started_at_ms,
            policy,
        })
    }
    #[staticmethod]
    fn standalone(py: Python<'_>, broker_type: String) -> PyResult<Self> {
        let kw = PyDict::new(py);
        kw.set_item("timezone", "UTC")?;
        let policy = py
            .import("axile.shared._native._core")?
            .getattr("AccountControlPolicy")?
            .call((), Some(&kw))?;
        Self::new(py, None, None, broker_type, policy.unbind(), None)
    }
    #[classattr]
    #[pyo3(name = "context_kind")]
    const CONTEXT_KIND: &'static str = "execution";
    #[classattr]
    #[pyo3(name = "operation_source")]
    const OPERATION_SOURCE: &'static str = "algorithm";
    #[classattr]
    #[pyo3(name = "source")]
    const SOURCE: &'static str = "algorithm";
    #[getter]
    fn termination_checkpoint(&self) -> Option<bool> {
        None
    }
    fn _now_ms(&self, py: Python<'_>) -> PyResult<i64> {
        Ok((self
            .wait_clock
            .call_method0(py, "time")?
            .extract::<f64>(py)?
            * 1000.) as i64)
    }
    #[pyo3(signature=(operation,call,*,symbol=None,metadata=None))]
    fn dispatch<'py>(
        slf: &Bound<'py, Self>,
        operation: &str,
        call: &Bound<'py, PyAny>,
        symbol: Option<&str>,
        metadata: Option<&Bound<'py, PyDict>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        request(slf.as_any(), operation, call, symbol, None, metadata)
    }
}
