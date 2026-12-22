use axile_storage::error::AnalysisError;
use axum::{
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use serde_json::{json, Value};

#[derive(Debug)]
pub(super) struct Error(pub StatusCode, pub Value, Option<u64>);

pub(super) type Result<T> = std::result::Result<T, Error>;

impl Error {
    pub fn new(status: u16, detail: impl Into<Value>) -> Self {
        Self(
            StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            detail.into(),
            None,
        )
    }

    fn rpc_fields(status: &tonic::Status) -> Value {
        status
            .metadata()
            .get_bin("axile-error-bin")
            .and_then(|v| v.to_bytes().ok())
            .and_then(|v| serde_json::from_slice(&v).ok())
            .unwrap_or_else(|| json!({}))
    }

    pub fn disconnected(status: &tonic::Status) -> Option<Self> {
        if status.code() != tonic::Code::FailedPrecondition {
            return None;
        }
        let fields = Self::rpc_fields(status);
        if fields["code"].as_str().is_some_and(|v| !v.is_empty()) {
            return None;
        }
        let mut error = Self::new(503, status.message());
        error.2 = fields["retry_after"].as_u64().filter(|n| *n > 0);
        Some(error)
    }

    pub fn rpc(status: &tonic::Status, message: &str) -> Self {
        let mut fields = Self::rpc_fields(status);
        let technical = fields["technical_detail"]
            .as_str()
            .filter(|s| !s.is_empty())
            .unwrap_or(status.message());
        let mut detail = json!({
            "message":format!("{message}：{technical}"),
            "technical_detail":technical,
            "traceback":fields["traceback"],
            "exception_type":"AccountRPCError",
            "retryable": fields["retryable"]==true,
        });
        for key in ["code", "error_id", "error_scope", "diagnostics"] {
            if !fields[key].is_null() {
                detail[key] = fields[key].take();
            }
        }
        Self::new(502, detail)
    }

    pub fn invalid(detail: impl Into<Value>) -> Self {
        Self::new(422, detail)
    }

    pub fn internal(error: impl std::fmt::Display) -> Self {
        eprintln!("Axile 服务异常: {error}");
        Self::new(500, "服务器错误")
    }
}

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        let mut response = (self.0, Json(json!({"detail":self.1}))).into_response();
        if let Some(seconds) = self.2 {
            response
                .headers_mut()
                .insert(http::header::RETRY_AFTER, seconds.into());
        }
        response
    }
}

impl From<AnalysisError> for Error {
    fn from(error: AnalysisError) -> Self {
        let status = match error.code.as_str() {
            "ACCOUNT_NOT_FOUND" => return Self::new(404, "账户不存在"),
            "RECORD_NOT_FOUND" => return Self::new(404, "执行记录不存在"),
            "NOT_FOUND" | "PORTFOLIO_NOT_FOUND" => 404,
            "ARCHIVED" | "ACCOUNT_CONFLICT" | "PORTFOLIO_CONFLICT" => 409,
            "CONFLICT" | "VALIDATION" | "TARGET_INVALID" | "ACCOUNT_INPUT" | "PORTFOLIO_INPUT"
            | "INVALID_REQUEST" => 422,
            _ => return Self::new(503, json!({"code":error.code, "message":error.error})),
        };
        if let Some(config) = std::error::Error::source(&error)
            .and_then(|cause| cause.downcast_ref::<axile_storage::server::ConfigError>())
        {
            return Self::new(status, json!(config));
        }
        Self::new(status, error.error)
    }
}

impl From<tonic::Status> for Error {
    fn from(error: tonic::Status) -> Self {
        use tonic::Code;
        let status = match error.code() {
            Code::NotFound => 404,
            Code::Aborted | Code::FailedPrecondition => 409,
            Code::InvalidArgument => 422,
            Code::DeadlineExceeded => 504,
            _ => 503,
        };
        Self::new(status, error.message())
    }
}

impl From<tokio::task::JoinError> for Error {
    fn from(error: tokio::task::JoinError) -> Self {
        Self::internal(error)
    }
}

impl From<serde_json::Error> for Error {
    fn from(error: serde_json::Error) -> Self {
        Self::invalid(error.to_string())
    }
}
