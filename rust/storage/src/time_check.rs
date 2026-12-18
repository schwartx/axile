//! 时间检查单例的持久化；时间、NTP 和调度仍由 Python 提供。

use std::path::Path;

use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};

use crate::error::AnalysisError;
use crate::writer_scope::{immediate, open_writer};

fn database_error(error: rusqlite::Error) -> AnalysisError {
    AnalysisError::new("DATABASE_QUERY", error.to_string())
}

fn invalid_object(name: &str) -> AnalysisError {
    AnalysisError::new("INVALID_REQUEST", format!("{name} must be an object"))
}

fn object(value: &Value, name: &str) -> Result<(), AnalysisError> {
    value
        .is_object()
        .then_some(())
        .ok_or_else(|| invalid_object(name))
}

fn decode_object(encoded: &str) -> Result<Value, AnalysisError> {
    let value = serde_json::from_str(encoded)
        .map_err(|error| AnalysisError::new("DATABASE_READ", error.to_string()))?;
    object(&value, "stored time-check data")?;
    Ok(value)
}

fn read_settings(connection: &Connection) -> Result<Option<Value>, AnalysisError> {
    let row: Option<(i64, String)> = connection
        .query_row(
            "SELECT version, data FROM time_check_settings WHERE id=1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(database_error)?;
    row.map(|(version, encoded)| {
        let mut value = decode_object(&encoded)?;
        value["version"] = json!(version);
        Ok(value)
    })
    .transpose()
}

fn read_state(connection: &Connection) -> Result<Option<Value>, AnalysisError> {
    let encoded: Option<String> = connection
        .query_row("SELECT data FROM time_check_state WHERE id=1", [], |row| {
            row.get(0)
        })
        .optional()
        .map_err(database_error)?;
    encoded.map(|value| decode_object(&value)).transpose()
}

fn write_state(connection: &Connection, state: &Value) -> Result<(), AnalysisError> {
    connection
        .execute(
            "INSERT INTO time_check_state(id,data) VALUES(1,?1)
             ON CONFLICT(id) DO UPDATE SET data=excluded.data",
            [state.to_string()],
        )
        .map_err(database_error)?;
    Ok(())
}

fn default_state() -> Value {
    json!({"alerts": {}, "first_claimed": false})
}

fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64() != Some(0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(value) => !value.is_empty(),
        Value::Object(value) => !value.is_empty(),
    }
}

fn recover_state(mut state: Value, checked_at: &str) -> Result<Value, AnalysisError> {
    let remove_system = |value: &mut Value, name: &str| -> Result<(), AnalysisError> {
        value
            .as_object_mut()
            .ok_or_else(|| invalid_object(name))?
            .remove("system");
        Ok(())
    };
    if state.get("alerts").is_none() {
        state["alerts"] = json!({});
    }
    remove_system(&mut state["alerts"], "stored time-check alerts")?;
    if let Some(result) = state.get_mut("result").filter(|value| truthy(value)) {
        remove_system(result, "stored time-check result")?;
    }
    if state.get("running").is_some_and(truthy) {
        state["running"] = json!(false);
        state["alerts"]["interrupted"] = json!({
            "message": "上次检查因服务退出而中断",
            "checked_at": checked_at,
        });
    }
    Ok(state)
}

pub fn start(path: &str, request: &Value) -> Result<Value, AnalysisError> {
    object(&request["settings"], "settings")?;
    let checked_at = request["checked_at"]
        .as_str()
        .ok_or_else(|| AnalysisError::new("INVALID_REQUEST", "checked_at must be a string"))?;
    let connection = open_writer(Path::new(path))?;
    immediate(&connection, || {
        connection
            .execute(
                "INSERT INTO time_check_settings(id,version,data) VALUES(1,0,?1)
                 ON CONFLICT(id) DO NOTHING",
                [request["settings"].to_string()],
            )
            .map_err(database_error)?;
        let settings = read_settings(&connection)?;
        let state = recover_state(
            read_state(&connection)?.unwrap_or_else(default_state),
            checked_at,
        )?;
        write_state(&connection, &state)?;
        Ok(json!({"settings": settings, "state": state}))
    })
}

pub fn persist(path: &str, request: &Value) -> Result<Value, AnalysisError> {
    object(&request["state"], "state")?;
    let connection = open_writer(Path::new(path))?;
    immediate(&connection, || {
        write_state(&connection, &request["state"])?;
        Ok(Value::Null)
    })
}

pub fn save(path: &str, request: &Value) -> Result<Value, AnalysisError> {
    object(&request["settings"], "settings")?;
    let version = request["version"]
        .as_i64()
        .filter(|version| *version >= 0 && *version < i64::MAX)
        .ok_or_else(|| AnalysisError::new("INVALID_REQUEST", "invalid settings version"))?;
    let connection = open_writer(Path::new(path))?;
    immediate(&connection, || {
        let changed = connection
            .execute(
                "INSERT INTO time_check_settings(id,version,data) VALUES(1,?1,?2)
                 ON CONFLICT(id) DO UPDATE SET version=excluded.version,data=excluded.data
                 WHERE time_check_settings.version=?3",
                params![version + 1, request["settings"].to_string(), version],
            )
            .map_err(database_error)?;
        Ok(json!(changed == 1))
    })
}

pub fn claim(path: &str, _request: &Value) -> Result<Value, AnalysisError> {
    let connection = open_writer(Path::new(path))?;
    immediate(&connection, || {
        let mut state = read_state(&connection)?.unwrap_or_else(default_state);
        let claimed = !state.get("first_claimed").is_some_and(truthy);
        if claimed {
            state["first_claimed"] = json!(true);
            write_state(&connection, &state)?;
        }
        Ok(json!({"claimed": claimed, "state": state}))
    })
}
