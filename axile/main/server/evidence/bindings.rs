//! 对独立材料使用与证据归档相同的脱敏规则。
use pyo3::{exceptions::PyValueError, prelude::*, types::PyBytes};

use super::privacy::Redactor;

#[pyfunction]
fn evidence_redact<'py>(
    py: Python<'py>,
    internal: bool,
    account_id: i64,
    account_name: &str,
    value_json: &str,
    path: &str,
) -> PyResult<Bound<'py, PyBytes>> {
    let data = py
        .detach(|| {
            let value = serde_json::from_str(value_json)?;
            serde_json::to_vec(
                &Redactor::new(internal, account_id, account_name).clean(&value, path),
            )
        })
        .map_err(|err| PyValueError::new_err(err.to_string()))?;
    Ok(PyBytes::new(py, &data))
}

pub(crate) fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_function(wrap_pyfunction!(evidence_redact, m)?)?;
    Ok(())
}
