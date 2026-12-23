use super::PriceData;
pub use axile_core::runtime::price::validation::Validation;
use axile_core::runtime::price::validation::{self, FUTURE};
use pyo3::prelude::*;
#[pyfunction]
#[pyo3(signature=(quote, *, now, max_age, purpose, stock=false, future_tolerance=FUTURE))]
fn market_data_error(
    quote: Option<&PriceData>,
    now: f64,
    max_age: f64,
    purpose: &str,
    stock: bool,
    future_tolerance: f64,
) -> Option<&'static str> {
    validation::market_data_error(
        quote.map(|q| &q.0),
        now,
        max_age,
        purpose,
        stock,
        future_tolerance,
    )
}
#[pyfunction]
#[pyo3(signature=(quote, *, now, trading_day, purpose))]
fn ctp_market_data_error(
    quote: Option<&PriceData>,
    now: f64,
    trading_day: &str,
    purpose: &str,
) -> Option<&'static str> {
    validation::ctp_market_data_error(quote.map(|q| &q.0), now, trading_day, purpose)
}
pub(crate) fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_function(wrap_pyfunction!(market_data_error, m)?)?;
    m.add_function(wrap_pyfunction!(ctp_market_data_error, m)?)?;
    Ok(())
}
