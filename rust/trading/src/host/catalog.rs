//! 目录的 SDK 适配。请求与回执由账户的同一条 gRPC 流串行交付。
use super::{Account, Broker};
use crate::{
    accounting::payload,
    runtime::{id, pb, Error, Result},
};
use axile_storage::python::json_to_py;
use pyo3::{
    exceptions::{PyConnectionError, PyValueError},
    prelude::*,
    types::PyDict,
};
use serde_json::{json, Value};
use std::{
    sync::{Mutex, Weak},
    time::Duration,
};

type Source = Option<(String, Py<PyAny>)>;

#[pyclass(frozen)]
pub(super) struct Instruments {
    pub owner: Weak<Account>,
    pub source: Mutex<Source>,
    pub instrument: Py<PyAny>,
    pub error: Py<PyAny>,
}

pub(super) fn instruments(rows: &Bound<'_, PyAny>) -> PyResult<Vec<pb::Instrument>> {
    rows.try_iter()?
        .map(|row| {
            let row = row?;
            let get = |key: &str| row.getattr(key);
            let extra = PyDict::new(row.py());
            extra.call_method1("update", (get("extra")?,))?;
            Ok(pb::Instrument {
                exchange: get("exchange")?.extract()?,
                symbol: get("symbol")?.extract()?,
                kind: get("kind")?.extract()?,
                multiplier: get("multiplier")?.extract()?,
                tick: get("tick")?.extract()?,
                expiry: get("expiry")?.extract()?,
                extra_json: serde_json::to_vec(&payload(extra.as_any())?).unwrap(),
            })
        })
        .collect()
}

impl Broker {
    pub fn fetch(&self, request: pb::InstrumentsRequest) -> Result<pb::Instruments> {
        Python::attach(|py| {
            let catalog = self.catalog.get().unwrap().get();
            let expired = || Error::unavailable("合约来源已经失效");
            let query = catalog
                .source
                .lock()
                .unwrap()
                .as_ref()
                .filter(|(epoch, _)| epoch == &request.source_epoch)
                .map(|(_, query)| query.clone_ref(py))
                .ok_or_else(expired)?;
            let rows = query.call1(py, ((!request.full).then_some(request.symbols),))?;
            if catalog
                .source
                .lock()
                .unwrap()
                .as_ref()
                .is_none_or(|(epoch, _)| epoch != &request.source_epoch)
            {
                return Err(expired());
            }
            Ok(pb::Instruments {
                rows: instruments(rows.bind(py))?,
            })
        })
    }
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
            let extra = serde_json::from_slice(&row.extra_json)
                .map_err(|e| PyValueError::new_err(e.to_string()))?;
            result.set_item(
                key,
                self.instrument.call1(
                    py,
                    (
                        row.exchange,
                        row.symbol,
                        row.kind,
                        row.multiplier,
                        row.tick,
                        row.expiry,
                        json_to_py(py, &extra)?,
                    ),
                )?,
            )?;
        }
        Ok((result.unbind(), reply.waited_for_fill))
    }
}
