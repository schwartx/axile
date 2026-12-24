//! Only explicit plugin/script calls enter the Python event loop.
use crate::bindings::codec::payload;
use axile_storage::python::json_to_py;
use pyo3::prelude::*;
use pyo3_async_runtimes::{into_future_with_locals, TaskLocals};
use serde_json::Value;

use super::{Error, Result};

// 插件占用 GIL 时，让 Tokio 把网络和其他账户的任务交给可用线程。
fn with_python<T>(run: impl for<'py> FnOnce(Python<'py>) -> T) -> T {
    tokio::task::block_in_place(|| Python::attach(run))
}

pub(super) struct Callbacks {
    locals: TaskLocals,
    callbacks: std::collections::HashMap<String, Py<PyAny>>,
}

impl Callbacks {
    pub fn new(
        py: Python<'_>,
        callbacks: std::collections::HashMap<String, Py<PyAny>>,
    ) -> PyResult<Self> {
        Ok(Self {
            locals: TaskLocals::with_running_loop(py)?,
            callbacks,
        })
    }

    pub async fn call(&self, action: &'static str, request: Value) -> Result<Value> {
        let future = with_python(|py| {
            let context =
                super::trace::TraceOperation::capture().and_then(|op| Py::new(py, op).ok());
            let coroutine = self
                .callbacks
                .get(action)
                .ok_or_else(|| pyo3::exceptions::PyKeyError::new_err(action))?
                .call1(py, (json_to_py(py, &request)?, context))?;
            into_future_with_locals(&self.locals, coroutine.into_bound(py))
        })
        .map_err(exception)?;
        let result = future.await.map_err(exception)?;
        with_python(|py| payload(result.bind(py))).map_err(exception)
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
        // @trace 脚本适配器未完成调用
        trace!();
        Error::new(500, "服务器错误")
    })
}
