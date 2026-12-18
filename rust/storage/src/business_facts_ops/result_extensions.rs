//! 根扩展只保存未归属字段与原始证据，异常历史根值具有显式状态。

use rusqlite::Connection;
use serde_json::{json, Map, Value};

use super::encode::{audit_value, store_facts};
use super::result_head::HEAD_NAMES;
use crate::error::AnalysisError;

const FIELDS: &[(&str, &str)] = &[("memory", "json"), ("extra", "json")];
const DOMAINS: &[&str] = &[
    "reconciliation",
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
        &[HEAD_NAMES, DOMAINS].concat(),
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
