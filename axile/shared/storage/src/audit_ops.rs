//! 历史执行审计的只读查询。

use std::path::Path;

use rusqlite::{params, types::ValueRef, Connection, Row};
use serde_json::{json, Map, Value};

use crate::business_facts_ops::summary_refs;
use crate::error::AnalysisError;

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

pub(crate) fn decode_row(row: &Row<'_>, table: &str) -> Result<Value, AnalysisError> {
    let mut result = Map::new();
    for (index, name) in row.as_ref().column_names().iter().enumerate() {
        let json_column = matches!(
            (table, *name),
            ("execution_event", "details")
                | ("execution_artifact", "content")
                | ("execution_receipt", "legacy_payload" | "merged_ids")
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
        "execution_event" => "id,execution_id,account_id,broker_type,algorithm,schema_version,event_uid,event_type,status,reason_family,reason_code,symbol,intent_id,order_id,client_order_id,ts_local_created_us,ts_exchange_us,ts_persisted_us,seq,details",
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
    let broker_type = text(item, "broker_type")?
        .trim_matches(|ch: char| ch.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&ch))
        .to_lowercase();
    if broker_type.is_empty() || !item["details"].is_object() {
        return Err(invalid("事件交易接口或详情无效"));
    }
    item["broker_type"] = json!(broker_type);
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
