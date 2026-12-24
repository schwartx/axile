//! Read-only compatibility for archived diagnostics.
use pyo3::{exceptions::PyValueError, prelude::*};

#[pyfunction]
#[pyo3(signature=(paths,display=None))]
fn logging_read(
    py: Python<'_>,
    paths: Vec<std::path::PathBuf>,
    display: Option<bool>,
) -> PyResult<Py<PyAny>> {
    let records = py
        .detach(|| crate::log_reader::read(&paths, display))
        .map_err(PyValueError::new_err)?;
    crate::python::json_to_py(py, &serde_json::Value::Array(records))
}

pub fn register(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.add_function(wrap_pyfunction!(logging_read, module)?)?;
    Ok(())
}
