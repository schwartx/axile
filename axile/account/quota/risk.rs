//! 将 SDK 的额度凭据绑定到当前原生会话。
use crate::runtime::{Account, clock::AccountClock};
use super::{counters::{Counters,Shared,Identity,Permit},session::Session};
use axile_accounting::control::{Quota,Policy};
use pyo3::{prelude::*,exceptions::PyConnectionError};
use std::{cell::RefCell,sync::{Arc,Weak}};
// 公共端点按网络出口共享限流，签名请求使用各自的账户额度。
#[pyclass(name = "PublicRequests", module = "axile.shared._native._trading")]
#[derive(Default)]
pub(in crate::runtime) struct PublicRequests(Quota);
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

#[derive(Default)]
#[pyclass(subclass,name="Risk",module="axile.shared._native._trading")]
pub(crate) struct PyRisk(pub Shared);

#[pymethods]
impl PyRisk{
    #[new]
    fn new()->Self{Self::default()}
    #[pyo3(signature=(id,identity,source,policy,ms,path=None,active=None))]
    pub(in crate::runtime) fn open_control(&self,py:Python<'_>,id:String,identity:(Option<u128>,String),source:String,policy:Policy,ms:i64,path:Option<String>,active:Option<String>)->PyResult<()>{
        Ok(py.detach(||Counters::open_control(&self.0,id,identity,source,policy,ms,path,active))?)
    }
    fn wake(&self){self.0.lock().unwrap().wake();}
    fn interrupt(&self){self.0.lock().unwrap().0.interrupt();}
    fn signal(&self,ticket:Option<u64>){self.0.lock().unwrap().signal(ticket);}
}
#[pyclass(frozen)]
pub(in crate::runtime) struct Guard(pub Session,Option<Py<PyAny>>);
thread_local!{static CATALOG:RefCell<Option<Py<Guard>>>=const{RefCell::new(None)};}
impl Guard{
    pub(in crate::runtime) fn primary(py:Python<'_>,account:&Account)->PyResult<Option<Py<Self>>>{
        if let Some(guard)=CATALOG.with_borrow(|g|g.as_ref().map(|v|v.clone_ref(py))){return Ok(Some(guard));}
        account.risk.primary().map(|s|Py::new(py,Self(s,None))).transpose()
    }
}
#[pymethods]
impl Guard{
    #[getter] fn account_id(&self)->Option<u128>{self.0.identity.account_id}
    #[getter] fn execution_id(&self)->Option<&str>{self.0.identity.execution_id.as_deref()}
    #[getter] fn instance_id(&self)->&str{&self.0.identity.instance_id}
    #[getter] fn context_kind(&self)->&str{&self.0.identity.context_kind}
    #[getter] fn source(&self)->&str{&self.0.identity.source}
    #[getter] fn operation_source(&self)->String{self.0.operation_source()}
    #[getter] fn broker_type(&self)->&str{&self.0.identity.broker_type}
    #[getter] fn started_at_ms(&self)->i64{self.0.identity.started_at_ms}
    #[getter] fn storage_path(&self)->&str{&self.0.storage_path}
    #[getter] fn wait_clock(&self)->AccountClock{AccountClock(self.0.clock.clone())}
    #[getter] fn risk(&self)->PyRisk{PyRisk(self.0.risk.clone())}
    #[getter] fn policy(&self)->axile_storage::account::EffectiveAccountControlPolicy{self.0.policy.clone()}
    fn _now_ms(&self)->i64{self.0.clock.ms()}
    #[pyo3(signature=(operation,call,*,symbol=None,metadata=None))]
    fn dispatch<'py>(slf:&Bound<'py,Self>,operation:&str,call:&Bound<'py,PyAny>,symbol:Option<&str>,metadata:Option<&Bound<'py,pyo3::types::PyDict>>)->PyResult<Bound<'py,PyAny>>{
        super::dispatch::request(slf.as_any(),operation,call,symbol,None,metadata)
    }
    fn counter_mirror(&self,py:Python<'_>,payload:Vec<u8>)->PyResult<()>{Ok(py.detach(||self.0.stream.confirm(payload))?)}
    #[getter] fn termination_checkpoint(slf:&Bound<'_,Self>)->PyResult<Option<Py<PyAny>>>{
        if slf.get().0.control.is_some()||slf.get().1.is_some(){return Ok(Some(slf.getattr("checkpoint")?.unbind()));}Ok(None)
    }
    #[pyo3(signature=(_symbol=None))]
    fn checkpoint(&self,py:Python<'_>,_symbol:Option<&str>)->PyResult<()>{
        if let Some(check)=&self.1{check.call0(py)?;}
        if let Some(control)=&self.0.control{self.0.book.read(|b|control.checkpoint(b.interruption()))?;}
        Ok(())
    }
}

#[pyclass(frozen)]
pub(in crate::runtime) struct Lease{account:Weak<Account>,guard:Py<Guard>}
impl Lease{
    pub fn new(py:Python<'_>,account:&Arc<Account>,check:Option<Py<PyAny>>)->PyResult<Self>{
        let session=py.detach(||account.risk.lease(account,check.is_some()))?;
        Ok(Self{account:Arc::downgrade(account),guard:Py::new(py,Guard(session,check))?})
    }
}
#[pymethods]
impl Lease{
    fn __enter__(&self,py:Python<'_>)->Py<Guard>{
        if self.guard.get().1.is_some(){CATALOG.set(Some(self.guard.clone_ref(py)));}
        self.guard.clone_ref(py)
    }
    fn __exit__(&self,py:Python<'_>,_kind:&Bound<'_,PyAny>,_error:&Bound<'_,PyAny>,_tb:&Bound<'_,PyAny>)->PyResult<()>{
        let account=self.account.upgrade().ok_or_else(||PyConnectionError::new_err("账户已关闭"))?;
        let guard=self.guard.get();
        let catalog=guard.1.is_some();
        if catalog{CATALOG.set(None);}
        Ok(py.detach(||account.risk.release_lease(&account,guard.0.clone(),catalog))?)
    }
}
pub(in crate::runtime) fn acquire(io:&Bound<'_,PyAny>,risk:&Shared,identity:&Identity,op:&str,symbol:Option<&str>,order:Option<&str>,validate:Option<&Bound<'_,PyAny>>)->PyResult<usize>{
    let py=io.py();
    let permit:Permit=match validate{Some(check)=>check.call0()?.extract()?,None=>(None,false,None)};
    let guard=io.cast::<Guard>().ok().map(Bound::get);
    let source=io.getattr("operation_source")?.extract::<String>()?;
    let clock=io.getattr("wait_clock")?;
    let runtime=pyo3_async_runtimes::tokio::get_runtime();
    Counters::acquire(risk,&identity.instance_id,&source,op,symbol,order,permit,|checkpoint,check|{
        if let Some(g)=guard.filter(|_|checkpoint){g.checkpoint(py,symbol)?;}
        if let Some(f)=validate.filter(|_|check){f.call0()?;}
        Ok(())
    },||{
        if let Some(g)=guard{return Ok((g.0.clock.ms(),g.0.clock.monotonic()));}
        Ok((io.call_method0("_now_ms")?.extract()?,clock.call_method0("monotonic")?.extract()?))
    },|event,delay,ms,now|{
        if let Some(g)=guard{
            py.detach(||runtime.block_on(Counters::wait(event,&g.0.clock,delay.map(|d|now+d))));
        }else if let Some(seconds)=delay{
            let signal=py.import("threading")?.call_method0("Event")?;
            if !clock.call_method1("event_wait",(signal,seconds))?.is_truthy()? && clock.call_method0("monotonic")?.extract::<f64>()?<=now && io.call_method0("_now_ms")?.extract::<i64>()?<=ms{
                return Err(pyo3::exceptions::PyTimeoutError::new_err("流控等待已达到时钟边界"));
            }
        }else{py.detach(||runtime.block_on(event.notified()));}
        Ok(())
    })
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
        Ok(Guard::primary(py, &*self.account()?)?.map(Py::into_any))
    }
    #[getter]
    fn native(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        Ok(Py::new(py, PyRisk(self.account()?.risk.native.clone()))?.into_any())
    }
    fn background(&self, py: Python<'_>, _config: &Bound<'_, PyAny>) -> PyResult<Lease> {
        let account = self.account()?;
        Lease::new(py, &account, None)
    }
    fn catalog(
        &self,
        py: Python<'_>,
        _config: &Bound<'_, PyAny>,
        check: Py<PyAny>,
    ) -> PyResult<Lease> {
        let account = self.account()?;
        Lease::new(py, &account, Some(check))
    }
}
