//! 执行审计的持久化与读取;逐行隔离只适用于审计批次。

use std::path::Path;

use rusqlite::{params, types::ValueRef, Connection, Row};
use serde_json::{json, Map, Value};

use crate::business_facts_ops::summary_refs;
use crate::{error::AnalysisError, storage_connection, writer_scope};

fn invalid(message: impl ToString) -> AnalysisError {
    AnalysisError::new("EXECUTION_AUDIT", message.to_string())
}

fn sql(error: rusqlite::Error) -> AnalysisError {
    AnalysisError::new("EXECUTION_AUDIT_SQL", error.to_string())
}

fn text<'a>(row: &'a Value, key: &str) -> Result<&'a str, AnalysisError> {
    row.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| invalid(format!("审计字段 {key} 必须是字符串")))
}

fn integer(row: &Value, key: &str) -> Result<i64, AnalysisError> {
    row.get(key)
        .and_then(Value::as_i64)
        .ok_or_else(|| invalid(format!("审计字段 {key} 必须是整数")))
}

fn optional_text<'a>(row: &'a Value, key: &str) -> Result<Option<&'a str>, AnalysisError> {
    match row.get(key).unwrap_or(&Value::Null) {
        Value::Null => Ok(None),
        Value::String(value) => Ok(Some(value)),
        _ => Err(invalid(format!("审计字段 {key} 必须是字符串或 null"))),
    }
}

fn object_json(row: &Value, key: &str) -> Result<String, AnalysisError> {
    let value = row
        .get(key)
        .ok_or_else(|| invalid(format!("审计字段 {key} 缺失")))?;
    if !value.is_object() {
        return Err(invalid(format!("审计字段 {key} 必须是对象")));
    }
    serde_json::to_string(value).map_err(invalid)
}

fn inserted(result: rusqlite::Result<usize>, tokens: &[&str]) -> Result<bool, AnalysisError> {
    match result {
        Ok(_) => Ok(true),
        Err(error) => {
            let message = error.to_string().to_lowercase();
            if message.contains("unique") && tokens.iter().any(|token| message.contains(token)) {
                Ok(false)
            } else {
                Err(sql(error))
            }
        }
    }
}

fn insert_event(connection: &Connection, row: &Value) -> Result<bool, AnalysisError> {
    let event_type = text(row, "event_type")?.to_ascii_uppercase();
    if event_type == "ORDER_POSITION_RECONCILED" {
        if let Some(cursor) = row["details"]["terminal_cursor"].as_i64() {
            let changed: bool = connection.query_row(
                "SELECT EXISTS(SELECT 1 FROM execution_event e WHERE e.execution_id=?1 AND e.symbol=?2
                  AND e.id>?3 AND e.event_type='ORDER_TERMINAL' AND e.reason_family='EXCHANGE' AND e.status='SUCCESS'
                  AND json_extract(e.details,'$.order.filled_volume') > COALESCE(
                      (SELECT value FROM json_each(?4) WHERE key=e.order_id),-1))",
                params![text(row,"execution_id")?,optional_text(row,"symbol")?,cursor,row["details"]["reviewed_fills"].to_string()],
                |r| r.get(0),
            ).map_err(sql)?;
            if changed {
                return Ok(false);
            }
        }
    }
    inserted(
        connection.prepare_cached(
            "INSERT INTO execution_event(execution_id,account_id,channel,algorithm,schema_version,
             event_uid,event_type,status,reason_family,reason_code,symbol,intent_id,order_id,
             client_order_id,ts_local_created_us,ts_exchange_us,ts_persisted_us,seq,details)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19)",
        )
        .map_err(sql)?
        .execute(params![
            text(row, "execution_id")?,
            integer(row, "account_id")?,
            text(row, "channel")?,
            text(row, "algorithm")?,
            integer(row, "schema_version")?,
            text(row, "event_uid")?,
            event_type,
            text(row, "status")?,
            text(row, "reason_family")?,
            text(row, "reason_code")?,
            optional_text(row, "symbol")?,
            optional_text(row, "intent_id")?,
            optional_text(row, "order_id")?,
            optional_text(row, "client_order_id")?,
            crate::time_us::parse(text(row, "ts_local_created")?).map_err(invalid)?,
            optional_text(row, "ts_exchange")?
                .map(crate::time_us::parse)
                .transpose()
                .map_err(invalid)?,
            crate::time_us::parse(text(row, "ts_persisted")?).map_err(invalid)?,
            integer(row, "seq")?,
            object_json(row, "details")?,
        ]),
        &["execution_event.event_uid", "uq_execution_event_event_uid"],
    )
}

fn insert_artifact(connection: &Connection, row: &Value) -> Result<bool, AnalysisError> {
    if text(row, "artifact_type")?.eq_ignore_ascii_case("execution_summary") {
        return Err(invalid("EXECUTION_SUMMARY is derived from facts"));
    }
    inserted(
        connection.prepare_cached(
            "INSERT INTO execution_artifact(execution_id,artifact_type,schema_version,content,created_at_us)
             VALUES(?1,?2,?3,?4,?5)",
        )
        .map_err(sql)?
        .execute(params![
            text(row, "execution_id")?,
            text(row, "artifact_type")?.to_ascii_uppercase(),
            integer(row, "schema_version")?,
            object_json(row, "content")?,
            crate::time_us::parse(text(row, "created_at")?).map_err(invalid)?,
        ]),
        &["execution_artifact.execution_id", "execution_artifact.artifact_type",
            "uq_execution_artifact_execution_type"],
    )
}

pub fn append_execution_event(path: &str, request: &Value) -> Result<Value, AnalysisError> {
    let connection = storage_connection::open_writer(Path::new(path), false)?;
    writer_scope::immediate(&connection, || {
        insert_event(&connection, request).map(Value::Bool)
    })
}

pub fn append_execution_artifact(path: &str, request: &Value) -> Result<Value, AnalysisError> {
    let connection = storage_connection::open_writer(Path::new(path), false)?;
    writer_scope::immediate(&connection, || {
        insert_artifact(&connection, request).map(Value::Bool)
    })
}

fn notification(row: &Value) -> Value {
    json!({"execution_id":row["execution_id"],"account_id":row["account_id"],
        "event_type":row["event_type"],"symbol":row.get("symbol"),"seq":row["seq"]})
}

fn persist_batch(connection: &Connection, entries: &[Value]) -> Result<Value, AnalysisError> {
    writer_scope::immediate(connection, || {
        let mut count = 0;
        let mut notifications = Vec::new();
        let mut failures = Vec::new();
        for (index, entry) in entries.iter().enumerate() {
            connection
                .execute_batch("SAVEPOINT audit_row")
                .map_err(sql)?;
            let row = entry.get("row").unwrap_or(&Value::Null);
            let kind = entry.get("kind").and_then(Value::as_str);
            let result = match kind {
                Some("event") => insert_event(connection, row),
                Some("artifact") => insert_artifact(connection, row),
                _ => Err(invalid(
                    entry
                        .get("error")
                        .and_then(Value::as_str)
                        .unwrap_or("审计行类型无效"),
                )),
            };
            match result {
                Ok(inserted) => {
                    connection.execute_batch("RELEASE audit_row").map_err(sql)?;
                    if inserted {
                        count += 1;
                        if kind == Some("event") {
                            notifications.push(notification(row));
                        }
                    }
                }
                Err(error) => {
                    connection
                        .execute_batch("ROLLBACK TO audit_row; RELEASE audit_row")
                        .map_err(sql)?;
                    failures.push(json!({"index":index,"error":error.error}));
                }
            }
        }
        Ok(json!({"count":count,"notifications":notifications,"failures":failures}))
    })
}

pub fn append_execution_audit_batch(path: &str, request: &Value) -> Result<Value, AnalysisError> {
    let entries = request
        .get("entries")
        .and_then(Value::as_array)
        .ok_or_else(|| invalid("审计批次必须包含 entries"))?;
    if entries.len() > 8 {
        return Err(invalid("审计批次超过固定上限 8"));
    }
    if entries.is_empty() {
        return Ok(json!({"count":0,"notifications":[],"failures":[]}));
    }
    let connection = storage_connection::open_writer(Path::new(path), false)?;
    persist_batch(&connection, entries)
}

pub(crate) fn decode_row(row: &Row<'_>, table: &str) -> Result<Value, AnalysisError> {
    let mut result = Map::new();
    for (index, name) in row.as_ref().column_names().iter().enumerate() {
        let json_column = matches!(
            (table, *name),
            ("execution_event", "details")
                | ("execution_artifact", "content")
                | ("execution_intent", "payload")
                | ("account_control_event", "metadata")
        );
        let mut value = match row.get_ref(index).map_err(sql)? {
            ValueRef::Null => Value::Null,
            ValueRef::Integer(value) if table == "account_control_event" && *name == "counted" => {
                json!(value != 0)
            }
            ValueRef::Integer(value) => json!(value),
            ValueRef::Real(value) => Value::Number(
                serde_json::Number::from_f64(value).ok_or_else(|| invalid("审计数字不是有限值"))?,
            ),
            ValueRef::Text(bytes) => {
                let value = std::str::from_utf8(bytes).map_err(invalid)?;
                if json_column {
                    serde_json::from_str(value).map_err(invalid)?
                } else {
                    json!(value)
                }
            }
            ValueRef::Blob(_) => return Err(invalid("审计列不是文本")),
        };
        if matches!(
            (table, *name),
            ("execution_event", "event_type")
                | ("execution_artifact", "artifact_type")
                | ("account_control_event", "decision")
                | (
                    "account_control_counter_delta",
                    "bucket_type" | "scope_type"
                )
        ) {
            if let Some(value_text) = value.as_str() {
                value = json!(value_text.to_ascii_lowercase());
            }
        }
        result.insert((*name).to_owned(), value);
    }
    crate::time_us::decode_columns(table, &mut result).map_err(invalid)?;
    Ok(Value::Object(result))
}

fn list(connection: &Connection, request: &Value, table: &str) -> Result<Value, AnalysisError> {
    let execution_id = text(request, "execution_id")?;
    let skip = request.get("skip").and_then(Value::as_i64).unwrap_or(0);
    let limit = request.get("limit").and_then(Value::as_i64).unwrap_or(100);
    if skip < 0 || !(1..=500).contains(&limit) {
        return Err(invalid("审计分页范围无效"));
    }
    let count: i64 = connection
        .query_row(
            &format!("SELECT COUNT(*) FROM {table} WHERE execution_id=?1"),
            [execution_id],
            |row| row.get(0),
        )
        .map_err(sql)?;
    let columns = match table {
        "execution_event" => "id,execution_id,account_id,channel,algorithm,schema_version,event_uid,event_type,status,reason_family,reason_code,symbol,intent_id,order_id,client_order_id,ts_local_created_us,ts_exchange_us,ts_persisted_us,seq,details",
        _ => "id,execution_id,artifact_type,schema_version,content,created_at_us",
    };
    let mut statement = connection
        .prepare(&format!(
            "SELECT {columns} FROM {table} WHERE execution_id=?1 ORDER BY id LIMIT ?2 OFFSET ?3"
        ))
        .map_err(sql)?;
    let mut cursor = statement
        .query(params![execution_id, limit, skip])
        .map_err(sql)?;
    let mut data = Vec::new();
    while let Some(row) = cursor.next().map_err(sql)? {
        let mut item = decode_row(row, table)?;
        integer(&item, "id")?;
        integer(&item, "schema_version")?;
        if table == "execution_event" {
            item["details"] = summary_refs::resolve_event_details(connection, &item, None)?;
            public_event(&mut item)?;
        } else {
            item["content"] = summary_refs::resolve_artifact_content(connection, &item, None)?;
            enum_field(&item, "artifact_type", "standard_input|target_snapshot|account_snapshot|account_snapshot_before|position_confirmation|trade_rules_snapshot|market_snapshot|environment_snapshot")?;
            if !item["content"].is_object() {
                return Err(invalid("附件内容必须是对象"));
            }
        }
        data.push(item);
    }
    Ok(json!({"count":count,"data":data}))
}

fn enum_field(item: &Value, key: &str, choices: &str) -> Result<(), AnalysisError> {
    if choices
        .split('|')
        .any(|choice| item[key].as_str() == Some(choice))
    {
        Ok(())
    } else {
        Err(invalid(format!("审计字段 {key} 无效")))
    }
}

fn public_event(item: &mut Value) -> Result<(), AnalysisError> {
    integer(item, "account_id")?;
    integer(item, "seq")?;
    enum_field(item, "event_type", "execution_started|execution_termination_requested|execution_termination_acked|execution_terminated|input_snapshotted|instruments_waiting|instruments_ready|instruments_failed|target_computed|futures_close_planned|symbol_decision_made|symbol_skipped|order_submitted|order_acknowledged|order_terminal|order_terminal_pending|position_checkpoint|order_position_reconciled|execution_completed|execution_failed")?;
    enum_field(item, "status", "INFO|SUCCESS|WARNING|ERROR")?;
    enum_field(
        item,
        "reason_family",
        "INPUT|RISK|MARKET_RULE|ACCOUNT_STATE|EXECUTION_STRATEGY|EXCHANGE|SYSTEM",
    )?;
    let channel = text(item, "channel")?
        .trim_matches(|ch: char| ch.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&ch))
        .to_lowercase();
    if channel.is_empty() || !item["details"].is_object() {
        return Err(invalid("事件渠道或详情无效"));
    }
    item["channel"] = json!(channel);
    Ok(())
}

fn list_snapshot(path: &str, request: &Value, table: &str) -> Result<Value, AnalysisError> {
    crate::with_read_snapshot_errors(
        Path::new(path),
        |connection| list(connection, request, table),
        ("EXECUTION_AUDIT_SQL", "EXECUTION_AUDIT_SQL"),
    )
}

pub fn list_execution_events_json(path: &str, request: &Value) -> Result<Value, AnalysisError> {
    list_snapshot(path, request, "execution_event")
}

pub fn list_execution_artifacts_json(path: &str, request: &Value) -> Result<Value, AnalysisError> {
    list_snapshot(path, request, "execution_artifact")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn artifact_resolver_is_read_only_and_checks_explicit_account_and_execution() {
        let connection = crate::migrations::test_database();
        crate::business_facts_ops::persist_input(
            &connection,
            1,
            Some("e1"),
            "input",
            &json!("frozen"),
            "2026-10-23T09:00:00Z",
            None,
        )
        .unwrap();
        connection.execute_batch("PRAGMA query_only=ON").unwrap();
        let artifact = json!({"execution_id":"e1","artifact_type":"standard_input","content":{
            "business_facts_ref":{"version":1,"view":"input","input_id":"input"}}});
        let result =
            summary_refs::resolve_artifact_content(&connection, &artifact, Some(1)).unwrap();
        assert_eq!(result["input"], "frozen");
        let wrong_account =
            summary_refs::resolve_artifact_content(&connection, &artifact, Some(8)).unwrap_err();
        assert_eq!(wrong_account.code, "BUSINESS_FACTS_REFERENCE");
        let mut foreign = artifact;
        foreign["execution_id"] = json!("e2");
        let wrong_execution =
            summary_refs::resolve_artifact_content(&connection, &foreign, Some(1)).unwrap_err();
        assert_eq!(wrong_execution.code, "BUSINESS_FACTS_REFERENCE");
    }
}
