//! 将 SDK 的额度凭据绑定到当前原生会话。
use crate::runtime::{Account, clock::AccountClock};
use super::{counters::{Counters,Shared,Identity,Permit},session::Session};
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

enum Context {
    Account(Session),
    Standalone { wait_clock: Py<PyAny>, policy: Py<PyAny> },
}

#[pyclass(frozen, module = "axile.shared._native._trading")]
pub(in crate::runtime) struct Quota {
    pub(super) identity: Arc<Identity>,
    pub(super) counters: Shared,
    context: Context,
    check: Option<Py<PyAny>>,
}
thread_local!{static CATALOG:RefCell<Option<Py<Quota>>>=const{RefCell::new(None)};}
impl Quota {
    fn account(session: Session, check: Option<Py<PyAny>>) -> Self {
        Self {
            identity: session.identity.clone(),
            counters: session.risk.clone(),
            context: Context::Account(session),
            check,
        }
    }
    fn primary(py:Python<'_>,account:&Account)->PyResult<Option<Py<Self>>>{
        if let Some(guard)=CATALOG.with_borrow(|g|g.as_ref().map(|v|v.clone_ref(py))){return Ok(Some(guard));}
        account.risk.primary().map(|s|Py::new(py,Self::account(s,None))).transpose()
    }
    pub(super) fn session(&self) -> Option<&Session> {
        match &self.context {
            Context::Account(session) => Some(session),
            Context::Standalone { .. } => None,
        }
    }
    pub(super) fn now(&self, py: Python<'_>) -> PyResult<(i64, f64)> {
        match &self.context {
            Context::Account(s) => Ok((s.clock.ms(), s.clock.monotonic())),
            Context::Standalone { wait_clock, .. } => Ok((
                (wait_clock.call_method0(py, "time")?.extract::<f64>(py)? * 1000.) as i64,
                wait_clock.call_method0(py, "monotonic")?.extract(py)?,
            )),
        }
    }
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
        let counters = Shared::default();
        let instance_id = crate::runtime::id();
        let rules = policy.bind(py).call_method0("flow_input")?.extract()?;
        py.detach(|| Counters::open_control(
            &counters,
            instance_id.clone(),
            (account_id, broker_type.clone()),
            "algorithm".into(),
            rules,
            started_at_ms,
            None,
            None,
        ))?;
        Ok(Self {
            identity: Arc::new(Identity {
                account_id, execution_id, broker_type, instance_id, started_at_ms,
                context_kind: "execution".into(), source: "algorithm".into(),
            }),
            counters,
            context: Context::Standalone { wait_clock, policy },
            check: None,
        })
    }
    #[staticmethod]
    pub(super) fn standalone(py: Python<'_>, broker_type: String) -> PyResult<Self> {
        let kw = PyDict::new(py);
        kw.set_item("timezone", "UTC")?;
        let policy = py
            .import("axile.shared._native._core")?
            .getattr("AccountControlPolicy")?
            .call((), Some(&kw))?;
        Self::new(py, None, None, broker_type, policy.unbind(), None)
    }
    #[getter] fn account_id(&self)->Option<u128>{self.identity.account_id}
    #[getter] fn execution_id(&self)->Option<&str>{self.identity.execution_id.as_deref()}
    #[getter] fn instance_id(&self)->&str{&self.identity.instance_id}
    #[getter] fn context_kind(&self)->&str{&self.identity.context_kind}
    #[getter] fn source(&self)->&str{&self.identity.source}
    #[getter] fn operation_source(&self)->String{
        self.session().map_or_else(|| self.identity.source.clone(), |s| s.operation_source())
    }
    #[getter] fn broker_type(&self)->&str{&self.identity.broker_type}
    #[getter] fn started_at_ms(&self)->i64{self.identity.started_at_ms}
    #[getter] fn storage_path(&self)->Option<&str>{self.session().map(|s|s.storage_path.as_str())}
    #[getter] fn wait_clock(&self, py: Python<'_>)->PyResult<Py<PyAny>>{
        match &self.context {
            Context::Account(s) => Ok(Py::new(py, AccountClock(s.clock.clone()))?.into_any()),
            Context::Standalone { wait_clock, .. } => Ok(wait_clock.clone_ref(py)),
        }
    }
    #[getter] fn policy(&self, py: Python<'_>)->PyResult<Py<PyAny>>{
        match &self.context {
            Context::Account(s) => Ok(Py::new(py, s.policy.clone())?.into_any()),
            Context::Standalone { policy, .. } => Ok(policy.clone_ref(py)),
        }
    }
    #[pyo3(signature=(operation,call,*,symbol=None,metadata=None))]
    fn dispatch<'py>(slf:&Bound<'py,Self>,operation:&str,call:&Bound<'py,PyAny>,symbol:Option<&str>,metadata:Option<&Bound<'py,PyDict>>)->PyResult<Bound<'py,PyAny>>{
        super::dispatch::request(slf,operation,call,symbol,None,metadata)
    }
    #[getter] fn termination_checkpoint(slf:&Bound<'_,Self>)->PyResult<Option<Py<PyAny>>>{
        if slf.get().session().is_some_and(|s|s.control.is_some())||slf.get().check.is_some(){return Ok(Some(slf.getattr("checkpoint")?.unbind()));}Ok(None)
    }
    #[pyo3(signature=(_symbol=None))]
    fn checkpoint(&self,py:Python<'_>,_symbol:Option<&str>)->PyResult<()>{
        if let Some(check)=&self.check{check.call0(py)?;}
        if let Some(s)=self.session(){
            if let Some(control)=&s.control{s.book.read(|b|control.checkpoint(b.interruption()))?;}
        }
        Ok(())
    }
}

#[pyclass(frozen)]
pub(in crate::runtime) struct Lease{account:Weak<Account>,guard:Py<Quota>}
impl Lease{
    pub fn new(py:Python<'_>,account:&Arc<Account>,check:Option<Py<PyAny>>)->PyResult<Self>{
        let session=py.detach(||account.risk.lease(account,check.is_some()))?;
        Ok(Self{account:Arc::downgrade(account),guard:Py::new(py,Quota::account(session,check))?})
    }
}
#[pymethods]
impl Lease{
    fn __enter__(&self,py:Python<'_>)->Py<Quota>{
        if self.guard.get().check.is_some(){CATALOG.set(Some(self.guard.clone_ref(py)));}
        self.guard.clone_ref(py)
    }
    fn __exit__(&self,py:Python<'_>,_kind:&Bound<'_,PyAny>,_error:&Bound<'_,PyAny>,_tb:&Bound<'_,PyAny>)->PyResult<()>{
        let account=self.account.upgrade().ok_or_else(||PyConnectionError::new_err("账户已关闭"))?;
        let guard=self.guard.get();
        let catalog=guard.check.is_some();
        if catalog{CATALOG.set(None);}
        Ok(py.detach(||account.risk.release_lease(&account,guard.session().unwrap().clone(),catalog))?)
    }
}
impl Quota {
    pub(super) fn acquire(&self,py:Python<'_>,op:&str,symbol:Option<&str>,order:Option<&str>,validate:impl Fn()->PyResult<Permit>)->PyResult<usize>{
        let permit=validate()?;
        let runtime=pyo3_async_runtimes::tokio::get_runtime();
        Counters::acquire(&self.counters,&self.identity.instance_id,&self.operation_source(),op,symbol,order,permit,|checkpoint,check|{
            if checkpoint {self.checkpoint(py,symbol)?;}
            if check{validate()?;}
            Ok(())
        },||self.now(py),|event,delay,ms,now|{
            match &self.context {
                Context::Account(s) => py.detach(||runtime.block_on(Counters::wait(event,&s.clock,delay.map(|d|now+d)))),
                Context::Standalone { wait_clock, .. } => if let Some(seconds)=delay {
                    let signal=py.import("threading")?.call_method0("Event")?;
                    if !wait_clock.bind(py).call_method1("event_wait",(signal,seconds))?.is_truthy()? {
                        let (end_ms,end)=self.now(py)?;
                        if end<=now && end_ms<=ms {
                            return Err(pyo3::exceptions::PyTimeoutError::new_err("流控等待已达到时钟边界"));
                        }
                    }
                } else {py.detach(||runtime.block_on(event.notified()));}
            }
            Ok(())
        })
    }
}

#[pyclass(frozen)]
pub(in crate::runtime) struct AccountRisk(pub(in crate::runtime) Weak<Account>);
impl AccountRisk {
    fn account(&self) -> PyResult<Arc<Account>> {
        self.0.upgrade().ok_or_else(|| pyo3::exceptions::PyConnectionError::new_err("账户已关闭"))
    }
}

#[pymethods]
impl AccountRisk {
    #[getter]
    fn primary(&self, py: Python<'_>) -> PyResult<Option<Py<PyAny>>> {
        Ok(Quota::primary(py, &*self.account()?)?.map(Py::into_any))
    }
    fn background(&self, py: Python<'_>) -> PyResult<Lease> {
        let account = self.account()?;
        Lease::new(py, &account, None)
    }
    fn catalog(
        &self,
        py: Python<'_>,
        check: Py<PyAny>,
    ) -> PyResult<Lease> {
        let account = self.account()?;
        Lease::new(py, &account, Some(check))
    }
}
