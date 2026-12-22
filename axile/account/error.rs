use axile_storage::error::AnalysisError;
use serde_json::{json, Value};
use tonic::{metadata::MetadataValue, Code, Status};

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, Clone)]
pub struct Error {
    pub code: Code,
    pub message: String,
    pub details: Box<Value>,
}

impl Error {
    pub fn new(code: Code, message: impl Into<String>) -> Self {
        let message = message.into();
        Self {
            code,
            details: Box::new(json!({"message":message,"technical_detail":message})),
            message,
        }
    }
    pub fn terminated(feedback: Value) -> Self {
        let mut error = Self::new(
            Code::Cancelled,
            feedback["reason"].as_str().unwrap_or("执行终止"),
        );
        error.details["termination"] = feedback;
        error
    }
    pub fn invalid(message: impl Into<String>) -> Self {
        Self::new(Code::InvalidArgument, message)
    }
    pub fn busy(message: impl Into<String>) -> Self {
        Self::new(Code::Aborted, message)
    }
    pub fn missing(message: impl Into<String>) -> Self {
        Self::new(Code::NotFound, message)
    }
    pub fn unavailable(message: impl Into<String>) -> Self {
        Self::new(Code::FailedPrecondition, message)
    }
    pub fn blocked(code: &str, message: impl Into<String>) -> Self {
        let mut e = Self::unavailable(message);
        e.details["code"] = json!(code);
        e.details["blocked"] = json!(true);
        e
    }
    pub fn unsupported(message: impl Into<String>) -> Self {
        Self::new(Code::Unimplemented, message)
    }
    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(Code::Internal, message)
    }
    pub fn interrupts_execution(&self) -> bool {
        self.details["requires_session_recovery"] == true
            || self.details.get("termination").is_some()
    }
    pub fn reason(&self) -> Option<&str> {
        self.details["code"].as_str()
    }

    pub fn status(self) -> Status {
        let message = match self.code {
            Code::FailedPrecondition if self.details["not_initialized"] == true => "柜台尚未初始化",
            Code::FailedPrecondition => "账户会话或合约来源不可用",
            Code::DeadlineExceeded => "交易接口操作超时",
            Code::Aborted => &self.message,
            Code::NotFound => "未找到对应账户记录",
            Code::Unimplemented => "交易接口不支持此操作",
            Code::InvalidArgument => "请求参数或账户身份无效",
            _ => "操作未完成，请核对账户状态",
        };
        let mut status = Status::new(self.code, message);
        status.metadata_mut().insert_bin(
            "axile-error-bin",
            MetadataValue::from_bytes(&super::encode(&self.details)),
        );
        status
    }
}

impl From<&Error> for axile_accounting::engine::Failure {
    fn from(e: &Error) -> Self {
        let code = if e.details["order_rejected"] == true {
            "COMMON.ORDER.REJECTED"
        } else if e.details["cancel_rejected"] == true {
            "COMMON.CANCEL.FAILED"
        } else {
            e.reason().unwrap_or("COMMON.EXECUTION.ERROR")
        };
        Self {
            code: code.into(),
            message: e.message.clone(),
            blocked: e.details["blocked"] == true,
            retry_after: e.details["retry_after"].as_f64(),
        }
    }
}

impl From<AnalysisError> for Error {
    fn from(e: AnalysisError) -> Self {
        let mut issue = match e.code.as_str() {
            "INVALID_REQUEST" | "ACCOUNT_INPUT" | "INVALID_DATA" => Self::invalid(e.error),
            "ACCOUNT_BUSY" => Self::busy(e.error),
            _ => Self::internal(e.error),
        };
        issue.details["code"] = json!(e.code);
        issue
    }
}

impl From<tokio::task::JoinError> for Error {
    fn from(e: tokio::task::JoinError) -> Self {
        Self::internal(e.to_string())
    }
}
impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Self::internal(e.to_string())
    }
}
impl From<serde_json::Error> for Error {
    fn from(e: serde_json::Error) -> Self {
        Self::invalid(e.to_string())
    }
}

impl From<axile_accounting::resident::Error> for Error {
    fn from(error: axile_accounting::resident::Error) -> Self {
        use axile_accounting::resident::Error as LedgerError;
        match error {
            LedgerError::Invalid(message) => Self::invalid(message),
            LedgerError::Runtime(message) => Self::unavailable(message),
        }
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

#[cfg(feature = "python")]
use super::codec::payload;
#[cfg(feature = "python")]
pyo3::create_exception!(_core, Busy, PyRuntimeError);
#[cfg(feature = "python")]
use axile_storage::python::json_to_py;
#[cfg(feature = "python")]
use pyo3::{
    exceptions::{
        PyConnectionError, PyLookupError, PyNotImplementedError, PyRuntimeError, PyTimeoutError,
        PyValueError,
    },
    prelude::*,
    types::PyDict,
};

#[cfg(feature = "python")]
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

#[cfg(feature = "python")]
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
