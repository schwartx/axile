//! 常驻账户与调度记录。

use std::path::Path;

use rusqlite::params;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::error::AnalysisError;
use crate::storage_connection::open_reader;
use crate::writer_scope::{immediate, open_writer};

fn database(error: rusqlite::Error) -> AnalysisError {
    AnalysisError::new("DATABASE_QUERY", error.to_string())
}

fn request<T: serde::de::DeserializeOwned>(value: &Value) -> Result<T, AnalysisError> {
    serde_json::from_value(value.clone())
        .map_err(|error| AnalysisError::new("INVALID_REQUEST", error.to_string()))
}

/// 归档账户没有常驻进程，只提供恢复和组合绑定检查需要的公开字段。
pub fn account_directory(path: &str, _: &Value) -> Result<Value, AnalysisError> {
    let connection = open_reader(Path::new(path))?;
    let mut statement = connection.prepare(
        "SELECT id,name,broker_type,market,portfolio_id,archived_at_us FROM account ORDER BY id"
    ).map_err(database)?;
    let mut rows = statement.query([]).map_err(database)?;
    let mut ids = Vec::new();
    let mut archived = Vec::new();
    while let Some(row) = rows.next().map_err(database)? {
        let id: i64 = row.get(0).map_err(database)?;
        if row.get::<_, Option<i64>>(5).map_err(database)?.is_none() {
            ids.push(id);
        } else {
            archived.push(json!({
                "account_id":id, "name":row.get::<_,String>(1).map_err(database)?,
                "broker_type":row.get::<_,String>(2).map_err(database)?,
                "market":row.get::<_,String>(3).map_err(database)?,
                "portfolio_id":row.get::<_,Option<i64>>(4).map_err(database)?,
                "archived_at":crate::time_us::read(row,5).map_err(database)?,
            }));
        }
    }
    Ok(json!({"ids":ids,"archived":archived}))
}

pub fn resident_accounts(path: &str, _: &Value) -> Result<Value, AnalysisError> {
    let connection = open_reader(Path::new(path))?;
    let mut statement = connection
        .prepare("SELECT id FROM account WHERE archived_at_us IS NULL ORDER BY id")
        .map_err(database)?;
    let rows = statement
        .query_map([], |row| row.get::<_, i64>(0))
        .map_err(database)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(database)?;
    Ok(json!(rows))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Skip {
    account_id: i64,
    broker_type: String,
    triggered_at: String,
    calendar_id: String,
    calendar_day: String,
    calendar_label: String,
    reason_code: String,
}

pub fn record_schedule_skip(path: &str, value: &Value) -> Result<Value, AnalysisError> {
    let input: Skip = request(value)?;
    if ![
        "CALENDAR.CLOSED",
        "CALENDAR.NO_NIGHT_SESSION",
        "CALENDAR.SESSION_CLOSED",
        "CALENDAR.UNAVAILABLE",
        "BUSY",
    ]
    .contains(&input.reason_code.as_str())
    {
        return Err(AnalysisError::new("INVALID_REQUEST", "排程跳过原因无效"));
    }
    let triggered_us = crate::time_us::parse(&input.triggered_at).map_err(AnalysisError::from)?;
    let connection = open_writer(Path::new(path))?;
    immediate(&connection, || {
        connection.execute(
            "INSERT INTO schedule_skip(account_id,broker_type,triggered_at_us,calendar_id,calendar_day,calendar_label,reason_code)
             VALUES (?1,?2,?3,?4,?5,?6,?7)",
            params![input.account_id,input.broker_type,triggered_us,input.calendar_id,input.calendar_day,input.calendar_label,input.reason_code],
        ).map_err(database)?;
        Ok(json!({"id":connection.last_insert_rowid()}))
    })
}
