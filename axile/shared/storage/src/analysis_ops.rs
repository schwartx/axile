//! 按账户、源版本和计算版本核对分析提交。

use std::path::Path;

use rusqlite::{params, Connection};
use serde_json::{json, Value};

use crate::error::AnalysisError;

fn invalid(message: &str) -> AnalysisError {
    AnalysisError::new("INVALID_REQUEST", message)
}

fn database_error(error: rusqlite::Error) -> AnalysisError {
    AnalysisError::new("ANALYSIS_DATABASE", error.to_string())
}

fn integer(request: &Value, key: &str) -> Result<i64, AnalysisError> {
    request
        .get(key)
        .and_then(Value::as_i64)
        .ok_or_else(|| invalid(&format!("{key} must be an integer")))
}

fn text<'a>(request: &'a Value, key: &str) -> Result<&'a str, AnalysisError> {
    request
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| invalid(&format!("{key} must be a string")))
}

fn committed(connection: &Connection, request: &Value) -> Result<Value, AnalysisError> {
    let account = integer(request, "account_id")?;
    let source = integer(request, "source_version")?;
    let logic = text(request, "logic_version")?;
    let engine = text(request, "engine_version")?;
    connection.query_row("SELECT EXISTS(SELECT 1 FROM analysis_state WHERE account_id=?1 AND range_key='all' AND version=?2 AND logic_version=?3 AND engine_version=?4)",params![account,source,logic,engine],|r|r.get::<_,bool>(0)).map(|v|json!(v)).map_err(database_error)
}

pub fn commit_confirmed(path: &str, request: &Value) -> Result<Value, AnalysisError> {
    crate::with_read_snapshot(Path::new(path), |connection| committed(connection, request))
}
