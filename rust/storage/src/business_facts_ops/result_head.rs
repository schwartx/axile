//! 终态主列、展示摘要及有序撤单失败证据;实时写入与迁移共用。

use rusqlite::Connection;
use serde_json::{json, Map, Value};

use super::encode::{audit_value, is_truthy, store_columns};
use super::facts_error;
use crate::error::AnalysisError;

const HEAD_FIELDS: &[(&str, &str)] = &[
    ("symbol", "text"),
    ("technical_detail", "text"),
    ("status", "text"),
    ("task_status", "text"),
    ("error", "text"),
    ("outcome", "text"),
    ("outcome_reason", "text"),
    ("reason_code", "text"),
    ("msg", "text"),
    ("execution_kind", "text"),
    ("channel_type", "text"),
    ("execution_time", "number"),
    ("success", "boolean"),
];
const TERMINATION_FIELDS: &[(&str, &str)] = &[
    ("reason", "text"),
    ("mode", "text"),
    ("trigger", "text"),
    ("requested_at", "time"),
    ("acked_at", "time"),
    ("finished_at", "time"),
    ("cancel_attempted", "boolean"),
    ("forced", "boolean"),
    ("cancel_unconfirmed", "boolean"),
];
const COMMON_SESSION_CLOSED: &str = "COMMON.SESSION.CLOSED";

fn container_kind(payload: &Map<String, Value>, key: &str, array: bool) -> &'static str {
    match payload.get(key) {
        None => "absent",
        Some(Value::Null) => "null",
        Some(value)
            if if array {
                value.is_array()
            } else {
                value.is_object()
            } =>
        {
            "value"
        }
        _ => "invalid",
    }
}

pub(crate) fn outcome_from_status(status: &str) -> Option<&'static str> {
    match status {
        "SUCCEEDED" | "NOOP" => Some("completed"),
        "PARTIAL" => Some("not_reached"),
        "FAILED" => Some("error"),
        "BLOCKED" => Some("blocked"),
        _ => None,
    }
}

fn has_orders(result: &Map<String, Value>) -> bool {
    ["orders", "trades"]
        .iter()
        .any(|key| result.get(*key).is_some_and(is_truthy))
}

fn session_closed_scope(result: &Map<String, Value>) -> Option<&'static str> {
    if result.get("reason_code").and_then(Value::as_str) != Some(COMMON_SESSION_CLOSED)
        || result.get("task_status").and_then(Value::as_str) == Some("TERMINATED")
    {
        return None;
    }
    let status = result.get("status").and_then(Value::as_str)?;
    if !["BLOCKED", "PARTIAL"].contains(&status) || status == "BLOCKED" && has_orders(result) {
        return None;
    }
    let empty = Map::new();
    let symbols = match result.get("symbol_results") {
        None => &empty,
        Some(symbols) => symbols.as_object()?,
    };
    if symbols.is_empty() {
        return (status == "BLOCKED").then_some("all");
    }
    let mut open = false;
    let mut closed = false;
    for item in symbols.values() {
        let item = item.as_object()?;
        match item.get("status").and_then(Value::as_str)? {
            "SUCCEEDED" | "NOOP" => open = true,
            "BLOCKED"
                if item.get("reason_code").and_then(Value::as_str)
                    == Some(COMMON_SESSION_CLOSED)
                    && !has_orders(item) =>
            {
                closed = true
            }
            _ => return None,
        }
    }
    if !closed {
        None
    } else if open {
        (status == "PARTIAL").then_some("partial")
    } else {
        (status == "BLOCKED").then_some("all")
    }
}

fn terminal_task_status(payload: &Map<String, Value>, is_success: i64) -> &'static str {
    if payload.get("outcome").and_then(Value::as_str) == Some("terminated") {
        "TERMINATED"
    } else if is_success == 1 {
        "SUCCEEDED"
    } else {
        match session_closed_scope(payload) {
            Some("all") => "SKIPPED",
            Some("partial") => "PARTIAL",
            _ => "FAILED",
        }
    }
}

/// 保存原字段及其展示投影。
pub(crate) fn execution_head_values(
    payload: &Value,
    is_success: Option<i64>,
) -> Result<Map<String, Value>, AnalysisError> {
    let empty = Map::new();
    let payload = payload.as_object().unwrap_or(&empty);
    let children = payload.keys().map(String::as_str).collect::<Vec<_>>();
    let (mut values, evidence) =
        store_columns(payload, HEAD_FIELDS, &children).map_err(facts_error)?;
    let normalized = payload;
    for name in ["status", "error", "outcome", "outcome_reason"] {
        values.insert(
            format!("display_{name}"),
            normalized
                .get(name)
                .filter(|value| value.is_string())
                .cloned()
                .unwrap_or(Value::Null),
        );
    }
    let input_kind = container_kind(payload, "inputs", false);
    values.insert("result_input_kind".into(), json!(input_kind));
    values.insert(
        "result_input_value".into(),
        if input_kind == "invalid" {
            audit_value(&payload["inputs"])
        } else {
            Value::Null
        },
    );
    values.insert("audit_evidence".into(), Value::Object(evidence));
    if !payload.contains_key("task_status") {
        if let Some(is_success) = is_success {
            values.insert(
                "task_status".into(),
                json!(terminal_task_status(payload, is_success)),
            );
        }
    }
    let kind = container_kind(payload, "termination", false);
    values.insert("termination_kind".into(), json!(kind));
    values.insert("termination_cancel_ids_kind".into(), json!("absent"));
    values.insert("termination_cancel_count".into(), Value::Null);
    for (name, _) in TERMINATION_FIELDS {
        values.insert(format!("termination_{name}"), Value::Null);
    }
    let mut termination_evidence = Map::new();
    if let Some(termination) = payload.get("termination").and_then(Value::as_object) {
        let (fields, metadata) = store_columns(
            termination,
            TERMINATION_FIELDS,
            &["cancel_failed_order_ids"],
        )
        .map_err(facts_error)?;
        termination_evidence = metadata;
        for (name, value) in fields {
            values.insert(format!("termination_{name}"), value);
        }
        let ids_kind = container_kind(termination, "cancel_failed_order_ids", true);
        values.insert("termination_cancel_ids_kind".into(), json!(ids_kind));
        if let Some(ids) = termination
            .get("cancel_failed_order_ids")
            .and_then(Value::as_array)
        {
            values.insert("termination_cancel_count".into(), json!(ids.len()));
        }
        if ids_kind == "invalid" {
            termination_evidence.insert(
                "cancel_ids_value".into(),
                termination["cancel_failed_order_ids"].clone(),
            );
        }
    } else if kind == "invalid" {
        termination_evidence.insert("value".into(), payload["termination"].clone());
    }
    values.insert(
        "termination_evidence".into(),
        Value::Object(termination_evidence),
    );
    Ok(values)
}

pub(crate) fn cancellation_rows(
    record_id: i64,
    result: &Value,
) -> Result<Vec<Map<String, Value>>, AnalysisError> {
    let mut failures = Vec::new();
    if let Some(ids) = result
        .get("termination")
        .and_then(|termination| termination.get("cancel_failed_order_ids"))
        .and_then(Value::as_array)
    {
        for (ordinal, order_id) in ids.iter().enumerate() {
            let payload = Map::from_iter([("order_id".into(), order_id.clone())]);
            let (mut row, evidence) =
                store_columns(&payload, &[("order_id", "identity")], &[]).map_err(facts_error)?;
            row.insert("record_id".into(), json!(record_id));
            row.insert("ordinal".into(), json!(ordinal));
            row.insert("audit_evidence".into(), Value::Object(evidence));
            failures.push(row);
        }
    }
    Ok(failures)
}

/// 初次插入已带主表字段的终态只写子行,避免重复推进 source_version。
pub(crate) fn write_result_cancellations(
    connection: &Connection,
    record_id: i64,
    result: &Value,
) -> Result<(), AnalysisError> {
    let rows = cancellation_rows(record_id, result)?;
    super::insert_rows(
        connection,
        "execution_termination_cancel_failure",
        &rows,
        &[
            ("record_id", "integer"),
            ("ordinal", "integer"),
            ("order_id", "json"),
            ("audit_evidence", "json"),
        ],
    )
}

pub(crate) const EXECUTION_HEAD_COLUMNS: &[(&str, &str)] = &[
    ("status", "text"),
    ("symbol", "text"),
    ("technical_detail", "text"),
    ("task_status", "text"),
    ("error", "text"),
    ("outcome", "text"),
    ("outcome_reason", "text"),
    ("reason_code", "text"),
    ("msg", "text"),
    ("execution_kind", "text"),
    ("channel_type", "text"),
    ("execution_time", "number"),
    ("success", "boolean"),
    ("display_status", "text"),
    ("display_error", "text"),
    ("display_outcome", "text"),
    ("display_outcome_reason", "text"),
    ("termination_reason", "text"),
    ("termination_mode", "text"),
    ("termination_trigger", "text"),
    ("termination_requested_at", "text"),
    ("termination_acked_at", "text"),
    ("termination_finished_at", "text"),
    ("termination_cancel_attempted", "boolean"),
    ("termination_forced", "boolean"),
    ("termination_cancel_unconfirmed", "boolean"),
    ("result_input_kind", "text"),
    ("result_input_value", "json"),
    ("audit_evidence", "json"),
    ("termination_evidence", "json"),
    ("termination_kind", "text"),
    ("termination_cancel_ids_kind", "text"),
    ("termination_cancel_count", "integer"),
];

pub(crate) fn insert_execution(
    connection: &Connection,
    row: &Map<String, Value>,
) -> Result<(), AnalysisError> {
    let columns = [
        &[
            ("execution_id", "text"),
            ("is_success", "integer"),
            ("account_id", "integer"),
            ("created_at", "text"),
        ][..],
        EXECUTION_HEAD_COLUMNS,
        &[("facts_complete", "boolean")],
    ]
    .concat();
    super::insert_rows(
        connection,
        "executerecord",
        std::slice::from_ref(row),
        &columns,
    )
}
