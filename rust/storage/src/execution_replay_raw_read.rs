//! Request-scoped native index snapshots; no caller-supplied SQL or writes.

use axile_replay::ReplayIndex as Connection;
use pyo3::{prelude::*, types::PyBytes};
use rusqlite::types::Value;
use serde_json::Value as Json;
use std::sync::Mutex;

use axile_replay::{failure, ReplayResult};

#[pyclass]
pub(super) struct ReplayIndex {
    connection: Mutex<Option<Connection>>,
}

fn error(error: impl std::fmt::Display) -> axile_replay::ReplayError {
    failure("INDEX", error.to_string())
}

impl ReplayIndex {
    fn with_index<T>(&self, read: impl FnOnce(&Connection) -> ReplayResult<T>) -> ReplayResult<T> {
        let guard = self.connection.lock().map_err(error)?;
        let connection = guard
            .as_ref()
            .ok_or_else(|| failure("STOPPED", "replay index is closed"))?;
        read(connection)
    }
}

#[pymethods]
impl ReplayIndex {
    #[new]
    fn new(py: Python<'_>, path: &str, progress: Py<PyAny>) -> PyResult<Self> {
        py.detach(|| {
            let path = std::path::Path::new(path);
            let progress = Mutex::new(progress);
            let connection = Connection::open_path(path, move || {
                Python::attach(|py| {
                    progress
                        .lock()
                        .ok()
                        .and_then(|callback| callback.bind(py).call0().ok())
                        .and_then(|v| v.extract::<i32>().ok())
                        .map(|n| n != 0)
                        .unwrap_or(true)
                })
            })?;
            Ok(Self {
                connection: Mutex::new(Some(connection)),
            })
        })
        .map_err(crate::execution_replay_python::raise)
    }

    fn lookup(
        &self,
        py: Python<'_>,
        operation: &str,
        parameters: &str,
    ) -> PyResult<(Vec<String>, Vec<Vec<Py<PyAny>>>)> {
        let (columns, rows) = py
            .detach(|| -> ReplayResult<_> {
                self.with_index(|connection| connection.lookup(operation, parameters))
            })
            .map_err(crate::execution_replay_python::raise)?;
        let rows = rows
            .into_iter()
            .map(|row| {
                row.into_iter()
                    .map(|value| -> PyResult<Py<PyAny>> {
                        Ok(match value {
                            Value::Null => py.None(),
                            Value::Integer(v) => v.into_pyobject(py)?.into_any().unbind(),
                            Value::Real(v) => v.into_pyobject(py)?.into_any().unbind(),
                            Value::Text(v) => v.into_pyobject(py)?.into_any().unbind(),
                            Value::Blob(v) => PyBytes::new(py, &v).into_any().unbind(),
                        })
                    })
                    .collect::<PyResult<Vec<_>>>()
            })
            .collect::<PyResult<Vec<_>>>()?;
        Ok((columns, rows))
    }

    fn close(&self, py: Python<'_>) -> PyResult<()> {
        py.detach(|| {
            self.connection.lock().map_err(error)?.take();
            Ok(())
        })
        .map_err(crate::execution_replay_python::raise)
    }

    fn locations<'py>(
        &self,
        py: Python<'py>,
        request: &str,
        context: &str,
    ) -> PyResult<Bound<'py, PyBytes>> {
        let response = py
            .detach(|| {
                let request = serde_json::from_str(request).map_err(error)?;
                let context: serde_json::Map<String, Json> =
                    serde_json::from_str(context).map_err(error)?;
                let mut page = self.with_index(|db| db.locations(&request))?;
                page.extend(context);
                serde_json::to_vec(&page).map_err(error)
            })
            .map_err(crate::execution_replay_python::raise)?;
        Ok(PyBytes::new(py, &response))
    }
}
