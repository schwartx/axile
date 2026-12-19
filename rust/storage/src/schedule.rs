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
    channel: String,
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
            "INSERT INTO schedule_skip(account_id,channel,triggered_at_us,calendar_id,calendar_day,calendar_label,reason_code)
             VALUES (?1,?2,?3,?4,?5,?6,?7)",
            params![input.account_id,input.channel,triggered_us,input.calendar_id,input.calendar_day,input.calendar_label,input.reason_code],
        ).map_err(database)?;
        Ok(json!({"id":connection.last_insert_rowid()}))
    })
}
