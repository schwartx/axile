use pyo3::prelude::*;
#[pyfunction]
pub fn futures_close_presets(compressed: bool) -> &'static [u8] {
    axile_core::futures_close::futures_close_presets(compressed)
}
#[pyfunction]
fn futures_product(symbol: &str) -> Option<String> {
    axile_accounting::futures::product(symbol)
}
#[pyfunction(signature = (symbol, exchange=""))]
fn contract_product(symbol: &str, exchange: &str) -> Option<(&'static str, &'static str)> {
    let prefix = axile_accounting::futures::contract_prefix(symbol)?;
    let (venue, code, _) = axile_accounting::china_futures::local_product(prefix, exchange)?;
    Some((venue, code))
}

#[pyfunction]
fn product_sessions() -> Vec<axile_accounting::china_futures::Product> {
    axile_accounting::china_futures::products().collect()
}

pub fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_function(wrap_pyfunction!(futures_close_presets, m)?)?;
    m.add_function(wrap_pyfunction!(contract_product, m)?)?;
    m.add_function(wrap_pyfunction!(product_sessions, m)?)?;
    m.add_function(wrap_pyfunction!(futures_product, m)?)?;
    m.add(
        "FUTURES_CLOSE",
        axile_storage::python::json_to_py(m.py(), &axile_core::futures_close::capability())?,
    )?;
    Ok(())
}
