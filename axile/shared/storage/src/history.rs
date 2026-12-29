//! 历史页与 Python 查询共用读快照和错误码。
use std::path::Path;

use crate::error::AnalysisError;
use rusqlite::Connection;
use serde_json::Value;

pub use crate::audit_ops::{list_execution_artifacts_json, list_execution_events_json};
pub use crate::control_audit::{
    control_audit_events, control_audit_executions, control_audit_summary,
};
pub use crate::notifications::{account_signal_records, signal_records};

pub fn changes(path: &str, request: &Value) -> Result<Vec<u8>, AnalysisError> {
    crate::accounts::changes::list_json(path, request)
}

pub fn snapshot(
    path: &str,
    query: impl FnOnce(&Connection) -> Result<Value, String>,
) -> Result<Vec<u8>, AnalysisError> {
    let value = crate::with_read_snapshot_errors(
        Path::new(path),
        |connection| query(connection).map_err(AnalysisError::from),
        ("DATABASE_BEGIN", "DATABASE_CLOSE"),
    )?;
    serde_json::to_vec(&value).map_err(|e| AnalysisError::caused_by("ANALYSIS_ERROR", e))
}
