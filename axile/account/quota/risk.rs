//! 将 SDK 的额度凭据绑定到当前原生会话。
use crate::runtime::{Account, clock::{self, AccountClock, Clock}};
use super::{counters::{Counters,Permit},session::{Guard,Session}};
use axile_accounting::control::Quota as PublicQuota;
use pyo3::{prelude::*,types::PyDict,exceptions::PyConnectionError};
use std::{cell::RefCell,sync::{Arc,Weak}};
// 公共端点按网络出口共享限流，签名请求使用各自的账户额度。
#[pyclass(name = "PublicRequests", module = "axile.shared._native._trading")]
#[derive(Default)]
pub(in crate::runtime) struct PublicRequests(PublicQuota);
#[pymethods]
impl PublicRequests {
    #[new]
    fn new() -> Self {
        Self::default()
    }
    fn available(&self, now: i64) -> bool {
        self.0.restricted_until(now).is_none()
    }
    fn limited(&mut self, scope: &str, until: i64) -> i64 {
        self.0.feedback(scope, until)
    }
}

#[pyclass(frozen, module = "axile.shared._native._trading")]
pub(in crate::runtime) struct Quota {
    pub(super) session: Session,
    pub(super) check: Option<Py<PyAny>>,
}
thread_local! { static CATALOG: RefCell<Option<Py<Quota>>> = const { RefCell::new(None) }; }

impl Quota {
    pub(super) fn primary(py: Python<'_>, account: &Account) -> PyResult<Option<Py<Self>>> {
        if let Some(guard) = CATALOG.with_borrow(|g| g.as_ref().map(|v| v.clone_ref(py))) {
            return Ok(Some(guard));
        }
        account.risk.primary().map(|session| Py::new(py, Self { session, check: None })).transpose()
    }

    pub(super) fn acquire(
        &self, py: Python<'_>, op: &str, symbol: Option<&str>, order: Option<&str>,
        validate: impl Fn() -> PyResult<Permit>,
    ) -> PyResult<usize> {
        let s = &self.session;
        let runtime = pyo3_async_runtimes::tokio::get_runtime();
        Counters::acquire(
            &s.risk, &s.identity.instance_id, &s.operation_source(), op, symbol, order, validate()?,
            |checkpoint, check| {
                if checkpoint { self.checkpoint(py)?; }
                if check { validate()?; }
                Ok(())
            },
            &s.clock,
            |event, until| py.detach(|| runtime.block_on(Counters::wait(event, &s.clock, until))),
        )
    }
}

#[pymethods]
impl Quota {
    #[new]
    #[pyo3(signature=(*,account_id,execution_id,broker_type,policy,wait_clock=None))]
    fn new(
        py: Python<'_>, account_id: Option<u128>, execution_id: Option<String>,
        broker_type: String, policy: &Bound<'_, PyAny>, wait_clock: Option<&AccountClock>,
    ) -> PyResult<Self> {
        let rules = policy.call_method0("flow_input")?.extract()?;
        let clock = wait_clock.map(|c| c.0.clone()).or_else(clock::installed).unwrap_or_else(|| Clock::new(None));
        let session = py.detach(|| Guard::standalone(account_id, broker_type, execution_id, rules, clock))?;
        Ok(Self { session, check: None })
    }

    #[staticmethod]
    pub(super) fn standalone(broker_type: String) -> PyResult<Self> {
        let clock = clock::installed().unwrap_or_else(|| Clock::new(None));
        let rules = ("UTC".into(), Default::default(), Default::default());
        let session = Guard::standalone(None, broker_type, None, rules, clock)?;
        Ok(Self { session, check: None })
    }

    #[getter]
    fn execution_id(&self) -> Option<&str> { self.session.identity.execution_id.as_deref() }
    #[getter]
    fn context_kind(&self) -> &str { &self.session.identity.context_kind }
    #[getter]
    fn operation_source(&self) -> String { self.session.operation_source() }

    #[pyo3(signature=(operation,call,*,symbol=None,metadata=None))]
    fn dispatch<'py>(slf: &Bound<'py, Self>, operation: &str, call: &Bound<'py, PyAny>,
        symbol: Option<&str>, metadata: Option<&Bound<'py, PyDict>>) -> PyResult<Bound<'py, PyAny>> {
        super::dispatch::request(slf, operation, call, symbol, None, metadata)
    }

    fn checkpoint(&self, py: Python<'_>) -> PyResult<()> {
        if let Some(check) = &self.check { check.call0(py)?; }
        if let Some(account) = &self.session.account {
            if let Some(control) = &account.control {
                account.book.read(|b| control.checkpoint(b.interruption()))?;
            }
        }
        Ok(())
    }
}

#[pyclass(frozen)]
pub(in crate::runtime) struct CatalogLease {
    account: Weak<Account>,
    quota: Py<Quota>,
}

#[pymethods]
impl CatalogLease {
    fn __enter__(&self, py: Python<'_>) -> Py<Quota> {
        CATALOG.set(Some(self.quota.clone_ref(py)));
        self.quota.clone_ref(py)
    }
    fn __exit__(&self, py: Python<'_>, _kind: &Bound<'_, PyAny>, _error: &Bound<'_, PyAny>, _tb: &Bound<'_, PyAny>) -> PyResult<()> {
        CATALOG.set(None);
        let account = self.account.upgrade().ok_or_else(|| PyConnectionError::new_err("账户已关闭"))?;
        let session = self.quota.get().session.clone();
        Ok(py.detach(|| account.risk.release_lease(&account, session, true))?)
    }
}

#[pyclass(frozen)]
pub(in crate::runtime) struct AccountRisk(pub(in crate::runtime) Weak<Account>);
impl AccountRisk {
    pub(super) fn account(&self) -> PyResult<Arc<Account>> {
        self.0.upgrade().ok_or_else(|| PyConnectionError::new_err("账户已关闭"))
    }
}

#[pymethods]
impl AccountRisk {
    #[getter]
    fn primary(&self, py: Python<'_>) -> PyResult<Option<Py<Quota>>> {
        Quota::primary(py, self.account()?.as_ref())
    }

    fn catalog(&self, py: Python<'_>, check: Py<PyAny>) -> PyResult<CatalogLease> {
        let account = self.account()?;
        let session = py.detach(|| account.risk.lease(&account, true))?;
        let quota = Py::new(py, Quota { session, check: Some(check) })?;
        Ok(CatalogLease { account: self.0.clone(), quota })
    }
}
