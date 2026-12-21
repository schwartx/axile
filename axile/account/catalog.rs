//! 目录只有一个上行流。每次只允许一个请求在途，取消后整流作废，迟到响应不能复用。
use super::{
    pb::{CatalogDemand, CatalogReply},
    server::Replies,
    Error, Result,
};
use prost::Message;
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::{mpsc, oneshot, watch, Notify};
use tonic::{Status, Streaming};

struct Request {
    demand: CatalogDemand,
    reply: oneshot::Sender<CatalogReply>,
}

pub(crate) struct Catalog {
    identity: Mutex<CatalogDemand>,
    link: watch::Sender<Option<mpsc::Sender<Request>>>,
    priority: Notify,
}

impl Default for Catalog {
    fn default() -> Self {
        Self {
            identity: Mutex::default(),
            link: watch::channel(None).0,
            priority: Notify::new(),
        }
    }
}

struct Connection(Arc<super::Account>);
impl Drop for Connection {
    fn drop(&mut self) {
        self.0.catalog.link.send_replace(None);
    }
}

impl Catalog {
    pub fn enabled(&self, value: bool) {
        let mut source = self.identity.lock().unwrap();
        if source.enabled != value {
            source.enabled = value;
            self.refresh();
        }
    }
    pub fn last_execution(&self, at: String) {
        self.identity.lock().unwrap().last_execution = at;
        self.refresh();
    }
    pub fn preheat(&self, session: String) {
        self.identity.lock().unwrap().preheat_session = session;
        self.refresh();
    }
    pub fn refresh(&self) {
        self.priority.notify_one();
    }
    pub fn bind(&self, epoch: String, broker: String) {
        let mut source = self.identity.lock().unwrap();
        source.source_epoch = epoch;
        source.broker_type = broker;
    }
    pub fn connected(&self) -> bool {
        self.link.borrow().is_some()
    }

    fn identify(&self, demand: &mut CatalogDemand) {
        let mut source = self.identity.lock().unwrap();
        if demand.symbols.is_empty() { demand.preheat_session = std::mem::take(&mut source.preheat_session); }
        demand.enabled = source.enabled;
        demand.last_execution.clone_from(&source.last_execution);
        demand.source_epoch.clone_from(&source.source_epoch);
        demand.broker_type.clone_from(&source.broker_type);
    }

    pub async fn request(&self, demand: CatalogDemand) -> Result<CatalogReply> {
        let unavailable = || Error::unavailable("合约目录连接已结束");
        let mut stream = self.link.subscribe();
        let sender = tokio::time::timeout(Duration::from_secs(5), stream.wait_for(Option::is_some))
            .await
            .map_err(|_| unavailable())?
            .map_err(|_| unavailable())?
            .as_ref()
            .unwrap()
            .clone();
        let (reply, rx) = oneshot::channel();
        sender
            .send(Request { demand, reply })
            .await
            .map_err(|_| unavailable())?;
        rx.await.map_err(|_| unavailable())
    }

    pub(super) fn serve(
        account: Arc<super::Account>,
        mut input: Streaming<Vec<u8>>,
    ) -> std::result::Result<Replies, Status> {
        let (sender, mut pending) = mpsc::channel(1);
        if !account.catalog.link.send_if_modified(|current| {
            if current.is_some() {
                return false;
            }
            *current = Some(sender);
            true
        }) {
            return Err(Status::already_exists("目录已有订阅"));
        }
        let connection = Connection(account);
        Ok(Box::pin(async_stream::try_stream! {
            let catalog=&connection.0.catalog;
            let mut initial=true;
            loop {
                let request=if initial {initial=false;None} else {
                    tokio::select!{
                        Some(request)=pending.recv()=>Some(request),
                        _=catalog.priority.notified()=>{
                            if catalog.identity.lock().unwrap().source_epoch.is_empty(){continue;}
                            None
                        }
                        _=input.message()=>break,
                    }
                };
                let (mut demand,mut response)=match request {
                    Some(r) if r.reply.is_closed()=>continue,
                    Some(r)=>(r.demand,Some(r.reply)),
                    None=>(CatalogDemand::default(),None),
                };
                catalog.identify(&mut demand);
                demand.as_of=super::clock::local(connection.0.clock.time_us()).format("%Y%m%d").to_string();
                yield demand.encode_to_vec();
                let data=if let Some(tx)=&mut response {
                    tokio::select!{r=input.message()=>r,_=tx.closed()=>break}
                }else{
                    tokio::time::timeout(Duration::from_secs(5),input.message()).await
                        .map_err(|_|Status::deadline_exceeded("目录注册超时"))?
                };
                let Some(data)=data? else{break};
                let reply=CatalogReply::decode(data.as_slice()).map_err(|_|Status::invalid_argument("无效目录回执"))?;
                if let Some(tx)=response{let _=tx.send(reply);}
            }
            drop(connection);
        }))
    }
}

use super::{Account, id, pb};
use std::sync::Weak;
use axile_storage::python::json_to_py;
use pyo3::{
    exceptions::{PyConnectionError, PyValueError},
    prelude::*,
    types::PyDict,
};
use serde_json::{json, Value};
type Source = Option<(String, Py<PyAny>)>;

#[pyclass(frozen)]
pub(super) struct Instruments {
    pub owner: Weak<Account>,
    pub source: Mutex<Source>,
    pub error: Py<PyAny>,
}

impl Instruments {
    fn account(&self) -> PyResult<std::sync::Arc<Account>> {
        self.owner
            .upgrade()
            .ok_or_else(|| PyConnectionError::new_err("账户已关闭"))
    }
    fn issue(&self, py: Python<'_>, message: &str, code: &str, causes: &[u8]) -> PyResult<PyErr> {
        let args = PyDict::new(py);
        if !causes.is_empty() {
            let causes: Value =
                serde_json::from_slice(causes).map_err(|e| PyValueError::new_err(e.to_string()))?;
            args.set_item("causes", json_to_py(py, &causes)?)?;
        }
        Ok(PyErr::from_value(
            self.error.bind(py).call((message, code), Some(&args))?,
        ))
    }

    fn request(
        &self,
        py: Python<'_>,
        demand: pb::CatalogDemand,
        timeout: Option<f64>,
        check: Option<Py<PyAny>>,
    ) -> PyResult<pb::CatalogReply> {
        let account = self.account()?;
        let reply=py.detach(move||pyo3_async_runtimes::tokio::get_runtime().block_on(async{
            let exchange=account.catalog.request(demand);
            tokio::pin!(exchange);
            let deadline=timeout.map(|seconds|account.clock.monotonic()+seconds);
            loop {
                if let Some(callback)=&check {Python::attach(|py|callback.call0(py))?;}
                tokio::select!{
                    result=&mut exchange=>return result.map_err(PyErr::from),
                    _=account.clock.wait_deadline(deadline.unwrap_or_default()),if deadline.is_some()=>return Ok(pb::CatalogReply{
                        error:"合约资料查询超时".into(),reason_code:"CATALOG.TIMEOUT".into(),..Default::default()}),
                    _=tokio::time::sleep(Duration::from_millis(100)),if check.is_some()=>()
                }
            }
        }))?;
        if !reply.error.is_empty() {
            return Err(self.issue(py, &reply.error, &reply.reason_code, &reply.causes_json)?);
        }
        Ok(reply)
    }
}

#[pymethods]
impl Instruments {
    #[pyo3(signature=(query,*,broker_type=""))]
    fn bind(&self, py: Python<'_>, query: Py<PyAny>, broker_type: &str) -> PyResult<()> {
        let epoch = id();
        *self.source.lock().unwrap() = Some((epoch.clone(), query));
        self.account()?.catalog.bind(epoch, broker_type.into());
        self.request(py, Default::default(), Some(5.), None)?;
        Ok(())
    }
    fn close(&self, py: Python<'_>) -> PyResult<()> {
        if self.source.lock().unwrap().take().is_none() {
            return Ok(());
        }
        let account = self.account()?;
        account.catalog.bind(String::new(), String::new());
        if account.catalog.connected() {
            let _ = self.request(py, Default::default(), Some(5.), None);
        }
        Ok(())
    }
    fn contract_parameters(
        &self,
        py: Python<'_>,
        account_id: i64,
        symbols: Vec<String>,
    ) -> PyResult<Py<PyAny>> {
        let mut fields = json!({});
        for batch in symbols.chunks(50) {
            let demand = pb::CatalogDemand {
                parameter_account_id: Some(account_id),
                symbols: batch.to_vec(),
                ..Default::default()
            };
            let reply = self.request(py, demand, Some(60.), None)?;
            let parameters: serde_json::Map<String, Value> =
                serde_json::from_slice(&reply.parameters_json)
                    .map_err(|e| PyValueError::new_err(e.to_string()))?;
            fields.as_object_mut().unwrap().extend(parameters);
        }
        json_to_py(py, &fields)
    }
    #[pyo3(signature=(symbols,checkpoint=None,timeout=None,*,require_specs=false))]
    fn ensure(
        &self,
        py: Python<'_>,
        symbols: &Bound<'_, PyAny>,
        checkpoint: Option<Py<PyAny>>,
        timeout: Option<f64>,
        require_specs: bool,
    ) -> PyResult<Py<PyDict>> {
        Ok(self
            .ensure_with_status(py, symbols, checkpoint, timeout, require_specs, false)?
            .0)
    }
    #[pyo3(signature=(symbols,checkpoint=None,timeout=None,*,require_specs=false,cache_only=false))]
    fn ensure_with_status(
        &self,
        py: Python<'_>,
        symbols: &Bound<'_, PyAny>,
        checkpoint: Option<Py<PyAny>>,
        timeout: Option<f64>,
        require_specs: bool,
        cache_only: bool,
    ) -> PyResult<(Py<PyDict>, bool)> {
        let symbols = symbols
            .try_iter()?
            .map(|v| v?.extract())
            .collect::<PyResult<Vec<String>>>()?;
        let demand = pb::CatalogDemand {
            symbols,
            timeout,
            require_specs,
            cache_only,
            ..Default::default()
        };
        let reply = self.request(py, demand, timeout, checkpoint)?;
        let result = PyDict::new(py);
        for (key, row) in reply.rows {
            result.set_item(key, row)?;
        }
        Ok((result.unbind(), reply.waited_for_fill))
    }
}
