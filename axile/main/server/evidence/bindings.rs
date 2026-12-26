//! 仅供离线检查历史日志和运行基准。HTTP 证据导出不再读取日志文件。
use pyo3::{exceptions::PyValueError, prelude::*, types::PyBytes};
use std::path::PathBuf;

use super::{logs, privacy::Redactor, Budget};

#[pyfunction]
fn evidence_logs<'py>(
    py: Python<'py>,
    directory: PathBuf,
    account_id: i64,
    ids: Vec<String>,
) -> PyResult<Bound<'py, PyBytes>> {
    let data = py.detach(move || {
        let capture = logs::collect(
            &directory,
            account_id,
            ids.into_iter().collect(),
            &mut Budget::new(),
        )
        .map_err(|err| PyValueError::new_err(err.1.to_string()))?;
        serde_json::to_vec(&capture).map_err(|err| PyValueError::new_err(err.to_string()))
    })?;
    Ok(PyBytes::new(py, &data))
}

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
    m.add_function(wrap_pyfunction!(evidence_logs, m)?)?;
    m.add_function(wrap_pyfunction!(evidence_redact, m)?)?;
    Ok(())
}
