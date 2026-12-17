//! 成交按出现位置保存，金额、单位与手续费均使用原始观察。

use rusqlite::Connection;
use serde_json::{json, Map, Value};

use super::encode::{audit_value, join_pointer, store_columns, valid, Rows};
use super::facts_error;
use super::result_orders::CONVERSION_FIELDS;
use crate::error::AnalysisError;

const TRADE_FIELDS: &[(&str, &str)] = &[
    ("trade_id", "identity"),
    ("symbol", "text"),
    ("order_id", "identity"),
    ("trade_time", "time"),
    ("trade_volume", "number"),
    ("trade_price", "number"),
    ("trade_value", "number"),
    ("extra", "json"),
];

fn conversion_row(record_id: i64, path: &str, value: &Value) -> Result<Map<String, Value>, String> {
    let (columns, evidence) = store_columns(
        value.as_object().unwrap_or(&Map::new()),
        CONVERSION_FIELDS,
        &[],
    )?;
    let Value::Object(mut row) = json!({
        "record_id": record_id, "trade_path": path,
        "state": if value.is_object() { "object" } else { "malformed" },
        "malformed_value": if value.is_object() { Value::Null } else { audit_value(value) },
        "audit_evidence": evidence
    }) else {
        unreachable!("object literal")
    };
    row.extend(columns);
    Ok(row)
}

fn trade_row(
    record_id: i64,
    collection_path: &str,
    ordinal: usize,
    value: &Value,
) -> Result<Map<String, Value>, String> {
    let payload = value.as_object();
    let (mut columns, evidence) = store_columns(
        payload.unwrap_or(&Map::new()),
        TRADE_FIELDS,
        &["value_conversion"],
    )?;
    // 既有事实表用 extra 列索引成交。只在写入时从标准字段投影，展示报文始终不参与计算。
    if let Some(record) = payload.filter(|p| p.contains_key("offset_flag")) {
        let mut facts = Map::new();
        for key in [
            "direction",
            "offset",
            "trading_day",
            "exchange_id",
            "hedge_flag",
            "position_side",
            "commission",
            "commission_asset",
            "order_sys_id",
            "client_order_id",
            "timestamp",
        ] {
            if let Some(value) = record
                .get(key)
                .filter(|v| !v.is_null() && v.as_str() != Some(""))
            {
                facts.insert(key.into(), value.clone());
            }
        }
        if let Some(flag) = record
            .get("offset_flag")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            facts.insert("offset_flag".into(), json!(flag));
            let direction = match record.get("direction").and_then(Value::as_str) {
                Some("BUY") => "0",
                Some("SELL") => "1",
                _ => "",
            };
            facts.insert("direction".into(), json!(direction));
        }
        columns.insert("extra".into(), Value::Object(facts));
    }
    let extra = columns.get("extra").and_then(Value::as_object);
    let commission = extra.and_then(|extra| extra.get("commission"));
    let fee = commission.filter(|value| !value.is_null() && valid(value, "number"));
    let currency = extra
        .and_then(|extra| extra.get("commission_asset"))
        .filter(|value| value.is_string());
    let Value::Object(mut row) = json!({
        "record_id": record_id, "path": join_pointer(collection_path, &ordinal.to_string()),
        "collection_path": collection_path, "ordinal": ordinal,
        "state": if payload.is_some() { "object" } else { "malformed" },
        "malformed_value": if payload.is_some() { Value::Null } else { audit_value(value) },
        "conversion_recorded": payload.is_some_and(|payload| payload.contains_key("value_conversion")),
        "fee": fee, "fee_currency": currency,
        "fee_state": match commission {
            None => "absent", Some(Value::Null) => "null",
            Some(_) if fee.is_some() => "value", _ => "invalid"
        },
        "audit_evidence": evidence
    }) else {
        unreachable!("object literal")
    };
    row.extend(columns);
    for key in ["trade_id", "order_id"] {
        let state = match payload.and_then(|payload| payload.get(key)) {
            None => "absent",
            Some(Value::Null) => "null",
            Some(_) if row[key].is_null() => "invalid",
            _ => "value",
        };
        row.insert(format!("{key}_state"), json!(state));
    }
    Ok(row)
}

fn append_collection(
    collections: &mut Vec<Map<String, Value>>,
    trades: &mut Vec<Map<String, Value>>,
    conversions: &mut Vec<Map<String, Value>>,
    record_id: i64,
    scope: &str,
    ordinal: usize,
    map_key: Option<&str>,
    group: &Map<String, Value>,
) -> Result<(), String> {
    let Some(value) = group.get("trades") else {
        return Ok(());
    };
    let path = join_pointer(scope, "trades");
    let Value::Object(collection) = json!({
        "record_id": record_id, "path": path, "parent_path": scope,
        "ordinal": ordinal, "map_key": map_key,
        "state": if value.is_array() { "array" } else { "malformed" },
        "member_count": value.as_array().map(Vec::len),
        "malformed_value": if value.is_array() { Value::Null } else { audit_value(value) },
        "audit_evidence": {}
    }) else {
        unreachable!("object literal")
    };
    collections.push(collection);
    if let Some(values) = value.as_array() {
        for (index, member) in values.iter().enumerate() {
            let row = trade_row(record_id, &path, index, member)?;
            if let Some(conversion) = member.get("value_conversion") {
                conversions.push(conversion_row(
                    record_id,
                    row["path"].as_str().expect("path"),
                    conversion,
                )?);
            }
            trades.push(row);
        }
    }
    Ok(())
}

/// 纯编码供终态事务与 0037 历史转换共用。
pub(crate) fn encode_trades(
    record_id: i64,
    payload: &Map<String, Value>,
) -> Result<(Rows, Rows, Rows), String> {
    let mut collections = Vec::new();
    let mut trades = Vec::new();
    let mut conversions = Vec::new();
    append_collection(
        &mut collections,
        &mut trades,
        &mut conversions,
        record_id,
        "",
        0,
        None,
        payload,
    )?;
    if let Some(symbols) = payload.get("symbol_results").and_then(Value::as_object) {
        for (ordinal, (key, value)) in symbols.iter().enumerate() {
            if let Some(group) = value.as_object() {
                append_collection(
                    &mut collections,
                    &mut trades,
                    &mut conversions,
                    record_id,
                    &join_pointer("/symbol_results", key),
                    ordinal,
                    Some(key),
                    group,
                )?;
            }
        }
    }
    Ok((collections, trades, conversions))
}

/// 只使用调用方连接，不开启或提交事务。
pub(crate) fn insert_trades(
    connection: &Connection,
    record_id: i64,
    payload: &Map<String, Value>,
) -> Result<(), AnalysisError> {
    let (collections, trades, conversions) =
        encode_trades(record_id, payload).map_err(facts_error)?;
    super::insert_rows(
        connection,
        "business_trade_collection",
        &collections,
        &[
            ("record_id", "integer"),
            ("path", "text"),
            ("parent_path", "text"),
            ("ordinal", "integer"),
            ("map_key", "text"),
            ("state", "text"),
            ("member_count", "integer"),
            ("malformed_value", "json"),
            ("audit_evidence", "json"),
        ],
    )?;
    super::insert_rows(
        connection,
        "business_trade",
        &trades,
        &[
            ("record_id", "integer"),
            ("path", "text"),
            ("collection_path", "text"),
            ("ordinal", "integer"),
            ("state", "text"),
            ("malformed_value", "json"),
            ("symbol", "text"),
            ("trade_time", "text"),
            ("trade_id", "json"),
            ("order_id", "json"),
            ("trade_volume", "number"),
            ("trade_price", "number"),
            ("trade_value", "number"),
            ("extra", "json"),
            ("trade_id_state", "text"),
            ("order_id_state", "text"),
            ("conversion_recorded", "boolean"),
            ("fee", "number"),
            ("fee_state", "text"),
            ("fee_currency", "text"),
            ("audit_evidence", "json"),
        ],
    )?;
    super::insert_rows(
        connection,
        "business_trade_conversion",
        &conversions,
        &[
            ("record_id", "integer"),
            ("trade_path", "text"),
            ("state", "text"),
            ("malformed_value", "json"),
            ("price_currency", "text"),
            ("value_currency", "text"),
            ("rate", "number"),
            ("reference", "json"),
            ("audit_evidence", "json"),
        ],
    )?;
    Ok(())
}
