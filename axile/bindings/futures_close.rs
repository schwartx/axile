use pyo3::prelude::*;

#[pyfunction]
pub fn futures_close_presets(compressed: bool) -> &'static [u8] {
    axile_core::futures_close::futures_close_presets(compressed)
}

pub fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_function(wrap_pyfunction!(futures_close_presets, m)?)?;
    m.add(
        "FUTURES_CLOSE",
        axile_storage::python::json_to_py(m.py(), &axile_core::futures_close::capability())?,
    )?;
    Ok(())
}
