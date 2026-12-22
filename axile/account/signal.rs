//! 国内期货读取本地品种规则。私有费率只向模拟账户指定的来源查询。
use super::{
    pb::{SignalParameterRequest, SignalParameters},
    server::Replies,
    Account,
};
use axile_storage::python::json_to_py;
use prost::Message;
use pyo3::{
    exceptions::{PyConnectionError, PyTimeoutError, PyValueError},
    prelude::*,
};
use serde_json::{json, Value};
use std::sync::Arc;
use tokio::sync::{mpsc, oneshot, Mutex};
use tonic::{Status, Streaming};

type Query = (SignalParameterRequest, oneshot::Sender<SignalParameters>);
pub(super) struct Queries {
    sender: mpsc::Sender<Query>,
    pending: Mutex<mpsc::Receiver<Query>>,
}

impl Queries {
    pub fn new() -> Self {
        let (sender, pending) = mpsc::channel(1);
        Self {
            sender,
            pending: Mutex::new(pending),
        }
    }
}

pub(super) fn serve(
    account: Arc<Account>,
    mut input: Streaming<Vec<u8>>,
) -> Result<Replies, Status> {
    Ok(Box::pin(async_stream::try_stream! {
        let signals = account.signals.as_ref().ok_or_else(|| Status::failed_precondition("仅模拟账户可查询费率"))?;
        let mut pending = signals.pending.lock().await;
        loop {
            let (request, mut reply) = tokio::select! {
                Some(query) = pending.recv() => query,
                _ = input.message() => break,
            };
            if reply.is_closed() { continue; }
            yield request.encode_to_vec();
            let data = tokio::select! {
                data = input.message() => data,
                _ = reply.closed() => break,
            };
            let Some(data) = data? else { break };
            let result = SignalParameters::decode(data.as_slice())
                .map_err(|_| Status::invalid_argument("无效费率回执"))?;
            let _ = reply.send(result);
        }
    }))
}

impl Account {
    pub(super) fn contract_parameters(
        &self,
        py: Python<'_>,
        account_id: Option<i64>,
        symbols: Vec<String>,
    ) -> PyResult<Py<PyAny>> {
        let Some(account_id) = account_id else {
            let values = py
                .detach(|| {
                    axile_storage::instrument_catalog::rules::parameters(&self.path, symbols)
                })
                .map_err(|e| PyValueError::new_err(e.to_string()))?;
            return json_to_py(py, &values);
        };
        let signals = self
            .signals
            .as_ref()
            .ok_or_else(|| PyValueError::new_err("仅模拟账户可查询费率"))?;
        let mut fields = json!({});
        for batch in symbols.chunks(50) {
            let request = SignalParameterRequest {
                account_id,
                symbols: batch.to_vec(),
            };
            let reply = py.detach(|| {
                pyo3_async_runtimes::tokio::get_runtime().block_on(async {
                    let (tx, rx) = oneshot::channel();
                    let query = async {
                        signals.sender.send((request, tx)).await.ok()?;
                        rx.await.ok()
                    };
                    tokio::select! {
                        reply = query => reply.ok_or_else(|| PyConnectionError::new_err("费率查询连接已结束")),
                        _ = self.clock.wait_deadline(self.clock.monotonic() + 60.) =>
                            Err(PyTimeoutError::new_err("费率查询超时")),
                    }
                })
            })?;
            if !reply.error.is_empty() {
                return Err(PyConnectionError::new_err(reply.error));
            }
            let values: serde_json::Map<String, Value> =
                serde_json::from_slice(&reply.parameters_json)
                    .map_err(|e| PyValueError::new_err(e.to_string()))?;
            fields.as_object_mut().unwrap().extend(values);
        }
        json_to_py(py, &fields)
    }
}
