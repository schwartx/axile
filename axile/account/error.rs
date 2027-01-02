use axile_storage::error::AnalysisError;
use prost::Message;
use serde_json::{json, Value};
use tonic::{metadata::MetadataValue, Code, Status};

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, Clone)]
pub(crate) struct QuotaBlock {
    pub failure: axile_accounting::activity::Failure,
    pub nested: bool,
}

#[derive(Debug, Clone)]
pub struct Error {
    pub code: Code,
    pub message: String,
    pub details: Box<Value>,
    // 仅由本地额度预检设置，交易接口返回的 details 不能作为公开错误的依据。
    pub(crate) quota_block: Option<Box<QuotaBlock>>,
}

impl Error {
    pub fn new(code: Code, message: impl Into<String>) -> Self {
        let message = message.into();
        Self {
            code,
            details: Box::new(json!({"message":message})),
            quota_block: None,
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
    pub fn interrupts_recovery(&self) -> bool {
        self.interrupts_execution() || self.details["error_scope"] == "account_connection"
    }
    pub fn reason(&self) -> Option<&str> {
        self.details["code"].as_str()
    }

    pub fn status(self) -> Status {
        let message = match self.code {
            Code::NotFound if self.reason() == Some("CATALOG.NOT_FOUND") => "合约资料不存在",
            Code::InvalidArgument if self.reason() == Some("CATALOG.AMBIGUOUS") => {
                "合约代码存在交易所歧义"
            }
            Code::DeadlineExceeded if self.reason() == Some("CATALOG.TIMEOUT") => {
                "合约资料查询超时"
            }
            Code::Unavailable if self.reason() == Some("CATALOG.UNAVAILABLE") => "合约资料不可用",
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
            MetadataValue::from_bytes(
                &axile_storage::quota::Field::from(*self.details).encode_to_vec(),
            ),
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
