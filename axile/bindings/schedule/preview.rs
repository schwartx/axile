use axile_core::runtime::schedule::preview::validate_phase;
use pyo3::{exceptions::PyValueError, prelude::*};

#[pyfunction]
fn validate_stock_phase(name: &str, time: &str, enabled: bool) -> PyResult<()> {
    validate_phase(name, time, enabled).map_err(PyValueError::new_err)
}

pub(crate) fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_function(wrap_pyfunction!(validate_stock_phase, m)?)
}
