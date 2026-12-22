//! Only explicit plugin/script calls enter the Python event loop.
use pyo3::{prelude::*, types::PyBytes};
use pyo3_async_runtimes::{into_future_with_locals, TaskLocals};
use serde_json::Value;

use super::{Error, Result};

// 插件占用 GIL 时，让 Tokio 把网络和其他账户的任务交给可用线程。
fn with_python<T>(run: impl for<'py> FnOnce(Python<'py>) -> T) -> T {
    tokio::task::block_in_place(|| Python::attach(run))
}

pub(super) struct Runtime {
    locals: TaskLocals,
    invoke: Py<PyAny>,
}

impl Runtime {
    pub fn new(py: Python<'_>, invoke: Py<PyAny>) -> PyResult<Self> {
        Ok(Self {
            locals: TaskLocals::with_running_loop(py)?,
            invoke,
        })
    }

    pub async fn invoke(&self, action: &'static str, request: Value) -> Result<Py<PyAny>> {
        let bytes = serde_json::to_vec(&request)?;
        let future = with_python(|py| {
            let coroutine = self.invoke.call1(py, (action, PyBytes::new(py, &bytes)))?;
            into_future_with_locals(&self.locals, coroutine.into_bound(py))
        })
        .map_err(exception)?;
        future.await.map_err(exception)
    }

    pub async fn bytes(&self, action: &'static str, request: Value) -> Result<Vec<u8>> {
        let data = self.invoke(action, request).await?;
        with_python(|py| data.extract(py)).map_err(exception)
    }

    pub async fn call(&self, action: &'static str, request: Value) -> Result<Value> {
        serde_json::from_slice(&self.bytes(action, request).await?).map_err(Error::internal)
    }
}

fn exception(err: PyErr) -> Error {
    with_python(|py| {
        let value = err.value(py);
        if let (Ok(status), Ok(body)) = (
            value
                .getattr("status_code")
                .and_then(|s| s.extract::<u16>()),
            value
                .getattr("detail_json")
                .and_then(|d| d.extract::<Vec<u8>>()),
        ) {
            if let Ok(detail) = serde_json::from_slice::<Value>(&body) {
                return Error::new(status, detail);
            }
        }
        err.print(py);
        Error::new(500, "服务器错误")
    })
}
