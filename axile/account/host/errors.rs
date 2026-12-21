//! 只把已知业务错误交给客户端。完整插件诊断供本机处理。
use super::Busy;
use crate::{host::payload, runtime::Error};
use axile_storage::python::json_to_py;
use pyo3::{
    exceptions::{
        PyConnectionError, PyLookupError, PyNotImplementedError, PyRuntimeError, PyTimeoutError,
        PyValueError,
    },
    prelude::*,
    types::PyDict,
};
use serde_json::json;
use tonic::Code;

impl From<PyErr> for Error {
    fn from(error: PyErr) -> Self {
        Python::attach(|py| {
            let value = error.value(py);
            let name = value
                .get_type()
                .name()
                .map(|s| s.to_string())
                .unwrap_or_default();
            let text = value
                .str()
                .map(|s| s.to_string())
                .unwrap_or_else(|_| name.clone());
            let field = |key: &str| {
                value
                    .getattr(key)
                    .ok()
                    .and_then(|v| payload(&v).ok())
                    .unwrap_or_default()
            };
            if name == "ExecutionTerminated" {
                let mut fields = json!({});
                for key in [
                    "trigger",
                    "reason",
                    "mode",
                    "acked_at",
                    "cancel_failed_order_ids",
                    "forced",
                    "cancel_attempted",
                    "cancel_unconfirmed",
                    "cancel_details",
                    "cancel_outcomes",
                    "raw_result",
                ] {
                    fields[key] = field(key);
                }
                return Error::terminated(fields);
            }
            let reason = field("reason_code");
            let code = if error.is_instance_of::<Busy>(py) {
                Code::Aborted
            } else if error.is_instance_of::<PyTimeoutError>(py) {
                Code::DeadlineExceeded
            } else if error.is_instance_of::<PyConnectionError>(py)
                || name == "CatalogError"
                || field("not_initialized") == true
            {
                Code::FailedPrecondition
            } else if error.is_instance_of::<PyLookupError>(py) {
                Code::NotFound
            } else if error.is_instance_of::<PyNotImplementedError>(py) {
                Code::Unimplemented
            } else if error.is_instance_of::<PyValueError>(py) {
                Code::InvalidArgument
            } else {
                Code::Internal
            };
            let mut e = Error::new(code, text);
            e.details["exception_type"] = json!(name);
            if !reason.is_null() {
                e.details["code"] = reason.clone();
                e.details["reason_code"] = reason;
            }
            for key in [
                "not_initialized",
                "trader_disconnected",
                "technical_detail",
                "execution_error",
                "error_scope",
                "retry_after",
                "retryable",
                "diagnostics",
                "error_id",
                "observation",
            ] {
                let data = field(key);
                if !data.is_null() {
                    e.details[key] = data;
                }
            }
            e.details["traceback"] = field("formatted_traceback");
            if e.details["traceback"].is_null() {
                if let Some(traceback) = error.traceback(py) {
                    if let Ok(text) = traceback.format() {
                        e.details["traceback"] = json!(text);
                    }
                }
            }
            e
        })
    }
}

impl From<Error> for PyErr {
    fn from(error: Error) -> Self {
        if let Some(feedback) = error.details.get("termination") {
            return Python::attach(|py| -> PyResult<PyErr> {
                let args = json_to_py(py, feedback)?;
                let kind = py
                    .import("axile.shared.termination")?
                    .getattr("ExecutionTerminated")?;
                Ok(PyErr::from_value(
                    kind.call((), Some(args.bind(py).cast::<PyDict>()?))?,
                ))
            })
            .unwrap_or_else(|e| e);
        }
        match error.code {
            Code::Aborted => Busy::new_err(error.message),
            Code::DeadlineExceeded => PyTimeoutError::new_err(error.message),
            Code::FailedPrecondition => PyConnectionError::new_err(error.message),
            Code::InvalidArgument => PyValueError::new_err(error.message),
            Code::Unimplemented => PyNotImplementedError::new_err(error.message),
            _ => PyRuntimeError::new_err(error.message),
        }
    }
}
