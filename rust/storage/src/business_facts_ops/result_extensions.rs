//! 根扩展只保存未归属字段与原始证据，异常历史根值具有显式状态。

use rusqlite::Connection;
use serde_json::{json, Map, Value};

use super::encode::{audit_value, store_facts};
use crate::error::AnalysisError;

const FIELDS: &[(&str, &str)] = &[("memory", "json"), ("extra", "json")];
const DOMAINS: &[&str] = &[
    "reconciliation",
    "status",
    "symbol",
    "technical_detail",
    "task_status",
    "error",
    "outcome",
    "outcome_reason",
    "reason_code",
    "msg",
    "execution_kind",
    "channel_type",
    "execution_time",
    "success",
    "termination",
    "inputs",
    "account_assets",
    "symbol_results",
    "orders",
    "trades",
    "first_ticks",
    "target_volume",
];

pub(crate) fn encode_extensions(
    record_id: i64,
    payload: &Map<String, Value>,
) -> Result<Map<String, Value>, String> {
    let (mut row, evidence) = store_facts(
        payload,
        FIELDS,
        DOMAINS,
        &[
            "server_notification_context",
            "worker_error",
            "replay_reference_quotes",
        ],
    )?;
    row.insert("record_id".into(), json!(record_id));
    row.insert("root_kind".into(), json!("object"));
    row.insert("root_value".into(), Value::Null);
    row.insert("audit_evidence".into(), Value::Object(evidence));
    Ok(row)
}

pub(crate) fn encode_result_root_state(
    record_id: i64,
    payload: &Value,
) -> Result<Map<String, Value>, String> {
    let kind =
        match payload {
            Value::Object(map) => return encode_extensions(record_id, map),
            Value::Null => "null",
            Value::String(_) | Value::Bool(_) | Value::Number(_) => "scalar",
            Value::Array(values) if values.is_empty() => "empty_list",
            _ => return Err(
                "Unsupported historical result root; expected object, null, scalar or empty list"
                    .into(),
            ),
        };
    encode_result_root_value(record_id, kind, payload)
}

/// 历史解析器显式保留原根类型，非有限标量的证据对象不能被误判成业务对象。
pub(crate) fn encode_result_root_value(
    record_id: i64,
    kind: &str,
    payload: &Value,
) -> Result<Map<String, Value>, String> {
    let valid = match kind {
        "object" => {
            return payload
                .as_object()
                .ok_or_else(|| "Execution result root value disagrees with its state".into())
                .and_then(|value| encode_extensions(record_id, value));
        }
        "null" => payload.is_null(),
        "empty_list" => payload.as_array().is_some_and(Vec::is_empty),
        "scalar" => {
            payload.is_string()
                || payload.is_boolean()
                || payload.is_number()
                || payload
                    .as_object()
                    .is_some_and(|value| value.len() == 1 && value.contains_key("invalid_number"))
        }
        _ => false,
    };
    if !valid {
        return Err("Execution result root value disagrees with its state".into());
    }
    let row = Map::from_iter([
        ("record_id".into(), json!(record_id)),
        ("memory".into(), Value::Null),
        ("extra".into(), Value::Null),
        ("root_kind".into(), json!(kind)),
        ("audit_evidence".into(), json!({})),
        ("root_value".into(), audit_value(payload)),
    ]);
    Ok(row)
}

pub(crate) fn write_result_extensions(
    connection: &Connection,
    record_id: i64,
    payload: &Value,
) -> Result<(), AnalysisError> {
    let row = encode_result_root_state(record_id, payload).map_err(super::facts_error)?;
    insert_extension(connection, &row)
}

pub(crate) fn insert_extension(
    connection: &Connection,
    row: &Map<String, Value>,
) -> Result<(), AnalysisError> {
    super::insert_rows(
        connection,
        "execution_extension",
        std::slice::from_ref(row),
        &[
            ("record_id", "integer"),
            ("memory", "json"),
            ("extra", "json"),
            ("root_kind", "text"),
            ("root_value", "json"),
            ("audit_evidence", "json"),
        ],
    )
}
