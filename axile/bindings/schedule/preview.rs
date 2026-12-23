use axile_core::runtime::schedule::{preview::validate_phase, Cron};
use pyo3::{exceptions::PyValueError, prelude::*};

#[pyfunction]
fn validate_account_cron(expr: &str) -> PyResult<()> {
    Cron::parse(expr).map_err(|error| PyValueError::new_err(error.message))?;
    Ok(())
}

#[pyfunction]
fn validate_stock_phase(name: &str, time: &str, enabled: bool) -> PyResult<()> {
    validate_phase(name, time, enabled).map_err(PyValueError::new_err)
}

pub(crate) fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_function(wrap_pyfunction!(validate_stock_phase, m)?)?;
    m.add_function(wrap_pyfunction!(validate_account_cron, m)?)
}
