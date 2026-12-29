use super::codec::payload;
use axile_core::runtime::Error;
use serde_json::json;
use tonic::Code;
pyo3::create_exception!(_core, Busy, PyRuntimeError);
use axile_storage::python::json_to_py;
use pyo3::{
    exceptions::{
        PyConnectionError, PyLookupError, PyNotImplementedError, PyRuntimeError, PyTimeoutError,
        PyValueError,
    },
    prelude::*,
    types::PyDict,
};

pub(crate) fn from_py(error: PyErr) -> Error {
    Python::attach(|py| {
        let value = error.value(py);
        let name = value
            .get_type()
            .name()
            .map(|s| s.to_string())
            .unwrap_or_default();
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
        // @trace $函数错误
        trace!(code);
        let summary = match code {
            Code::Aborted => "账户正在处理其他操作",
            Code::DeadlineExceeded => "操作超时",
            Code::FailedPrecondition => "交易接口尚未就绪",
            Code::NotFound => "找不到请求的记录",
            Code::Unimplemented => "交易接口不支持此操作",
            Code::InvalidArgument => "输入或函数返回值无效",
            _ => "账户操作未完成",
        };
        let mut e = Error::new(code, field("execution_error").as_str().unwrap_or(summary));
        if !reason.is_null() {
            e.details["code"] = reason;
        }
        for key in [
            "not_initialized",
            "trader_disconnected",
            "execution_error",
            "error_scope",
            "retry_after",
            "retryable",
            "error_id",
            "observation",
        ] {
            let data = field(key);
            if !data.is_null() {
                e.details[key] = data;
            }
        }
        e
    })
}

pub(crate) fn to_py(error: Error) -> PyErr {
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
    let exc = match error.code {
        Code::Aborted => Busy::new_err(error.message),
        Code::DeadlineExceeded => PyTimeoutError::new_err(error.message),
        Code::FailedPrecondition => PyConnectionError::new_err(error.message),
        Code::NotFound => PyLookupError::new_err(error.message),
        Code::InvalidArgument => PyValueError::new_err(error.message),
        Code::Unimplemented => PyNotImplementedError::new_err(error.message),
        _ => PyRuntimeError::new_err(error.message),
    };
    if let Some(reason) = error.details["code"]
        .as_str()
        .filter(|s| s.starts_with("CATALOG."))
    {
        if let Err(err) = Python::attach(|py| exc.value(py).setattr("reason_code", reason)) {
            return err;
        }
    }
    exc
}
