//! The offline benchmark shares the server's bounded native index reader.
use axile_replay::{failure, ReadBudget, ReplayIndex as Connection};
use pyo3::{prelude::*, types::PyBytes};
use std::{
    path::Path,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

#[pyclass]
pub(super) struct ReplayIndex {
    connection: Mutex<Option<Connection>>,
    budget: Arc<ReadBudget>,
}

#[pymethods]
impl ReplayIndex {
    #[new]
    fn new(py: Python<'_>, root: &str, account: u64) -> PyResult<Self> {
        py.detach(|| {
            let budget = ReadBudget::new(usize::MAX, Instant::now() + Duration::from_secs(2));
            let connection = Connection::open(Path::new(root), account, budget.progress())?;
            Ok(Self {
                connection: Mutex::new(Some(connection)),
                budget,
            })
        })
        .map_err(crate::execution_replay_python::raise)
    }

    fn close(&self, py: Python<'_>) -> PyResult<()> {
        py.detach(|| {
            self.connection
                .lock()
                .map_err(|e| failure("INDEX", e.to_string()))?
                .take();
            Ok(())
        })
        .map_err(crate::execution_replay_python::raise)
    }

    fn metadata<'py>(&self, py: Python<'py>, request: &str) -> PyResult<Bound<'py, PyBytes>> {
        let response = py
            .detach(|| {
                let request =
                    serde_json::from_str(request).map_err(|e| failure("INPUT", e.to_string()))?;
                let db = self
                    .connection
                    .lock()
                    .map_err(|e| failure("INDEX", e.to_string()))?;
                let db = db
                    .as_ref()
                    .ok_or_else(|| failure("STOPPED", "replay index is closed"))?;
                let page = db.metadata(&request, &self.budget)?;
                serde_json::to_vec(&page).map_err(|e| failure("INDEX", e.to_string()))
            })
            .map_err(crate::execution_replay_python::raise)?;
        Ok(PyBytes::new(py, &response))
    }
}
