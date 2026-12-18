//! 按出现位置拆分品种、数量换算及盘口数组,不重复订单和资产事实。

use rusqlite::Connection;
use serde_json::{json, Map, Value};

use super::encode::{audit_value, join_pointer, store_columns, valid, Rows};
use super::result_orders::CONVERSION_FIELDS;
use super::{facts_error, sql};
use crate::error::AnalysisError;

pub(crate) const SYMBOL_FIELDS: &[(&str, &str)] = &[
    ("symbol", "text"),
    ("algorithm", "text"),
    ("status", "text"),
    ("error", "text"),
    ("technical_detail", "text"),
    ("reason_code", "text"),
    ("outcome", "text"),
    ("outcome_reason", "text"),
    ("target_volume", "number"),
    ("final_volume", "number"),
    ("success", "boolean"),
    ("memory", "json"),
];
pub(crate) const SIZING_FIELDS: &[(&str, &str)] = &[
    ("symbol", "text"),
    ("sizing_mode", "text"),
    ("status", "text"),
    ("reason_code", "text"),
    ("account_weight", "number"),
    ("equity", "number"),
    ("reference_price", "number"),
    ("unit_multiplier", "number"),
    ("unit_notional", "number"),
    ("target_notional", "number"),
    ("raw_quantity", "number"),
    ("target_quantity", "number"),
    ("current_quantity", "number"),
    ("quantity_step", "number"),
    ("min_quantity", "number"),
    ("min_notional", "number"),
];
pub(crate) const TICK_FIELDS: &[(&str, &str)] = &[
    ("symbol", "text"),
    ("last_price", "number"),
    ("bids", "json"),
    ("asks", "json"),
    ("volume", "number"),
    ("turnover", "number"),
    ("timestamp", "integer"),
    ("update_time", "time"),
    ("timestamp_datetime", "time"),
    ("book_valid", "boolean"),
    ("extra", "json"),
];
const DELEGATED_FIELDS: &[&str] = &[
    "orders",
    "trades",
    "account_assets",
    "sizing",
    "first_tick",
    "availability",
];
const TARGET_FIELDS: &[(&str, &str)] = &[("value", "number")];

fn volume_state(value: &Value, key: &str) -> &'static str {
    let Some(payload) = value.as_object() else {
        return "absent";
    };
    if let Some(state) = super::encode::availability(payload, key) {
        return state;
    }
    match payload.get(key) {
        None => "absent",
        Some(Value::Null) => "null",
        Some(value) if valid(value, "number") => "value",
        _ => "invalid",
    }
}

fn encode_object(
    record_id: i64,
    path: &str,
    ordinal: usize,
    map_key: Option<&str>,
    value: &Value,
    specs: &[(&str, &str)],
    child_keys: &[&str],
) -> Result<Map<String, Value>, AnalysisError> {
    let mut row = Map::from_iter([
        ("record_id".into(), json!(record_id)),
        ("path".into(), json!(path)),
        ("ordinal".into(), json!(ordinal)),
        (
            "map_key".into(),
            map_key.map_or(Value::Null, |key| json!(key)),
        ),
    ]);
    if ["/symbol_results", "/first_ticks", "/target_volume"].contains(&path) {
        row.insert(
            "member_count".into(),
            value
                .as_object()
                .map_or(Value::Null, |members| json!(members.len())),
        );
    }
    let object = value.as_object();
    if specs == SYMBOL_FIELDS {
        for key in ["target_volume", "final_volume"] {
            row.insert(format!("{key}_state"), json!(volume_state(value, key)));
        }
        row.insert(
            "sizing_recorded".into(),
            json!(object.is_some_and(|payload| payload.contains_key("sizing"))),
        );
        row.insert(
            "tick_recorded".into(),
            json!(object.is_some_and(|payload| payload.contains_key("first_tick"))),
        );
    }
    if specs == SIZING_FIELDS {
        row.insert(
            "conversion_recorded".into(),
            json!(object.is_some_and(|payload| payload.contains_key("value_conversion"))),
        );
    }
    if let Some(payload) = object {
        let (columns, evidence) = if specs == TICK_FIELDS {
            super::encode::store_facts(payload, specs, child_keys, super::encode::TICK_FACTS)
        } else {
            store_columns(payload, specs, child_keys)
        }
        .map_err(facts_error)?;
        row.extend(columns);
        row.insert("node_kind".into(), json!("object"));
        row.insert("invalid_value".into(), Value::Null);
        row.insert("audit_evidence".into(), Value::Object(evidence));
    } else {
        row.extend(specs.iter().map(|(key, _)| (key.to_string(), Value::Null)));
        row.insert("invalid_value".into(), audit_value(value));
        row.insert("node_kind".into(), json!("value"));
        row.insert("audit_evidence".into(), json!({}));
    }
    Ok(row)
}

/// 顺序、空映射、异常节点以及映射键和原生品种身份分别保留。
pub(crate) fn encode_symbols(
    record_id: i64,
    result: &Value,
) -> Result<(Rows, Rows, Rows, Rows, Rows, Rows), AnalysisError> {
    let mut collections = Vec::new();
    let mut results = Vec::new();
    let mut sizings = Vec::new();
    let mut conversions = Vec::new();
    let mut ticks = Vec::new();
    let mut targets = Vec::new();
    for name in ["symbol_results", "first_ticks", "target_volume"] {
        let Some(collection) = result.get(name) else {
            continue;
        };
        let path = join_pointer("", name);
        let keys = collection
            .as_object()
            .map(|members| members.keys().map(String::as_str).collect::<Vec<_>>())
            .unwrap_or_default();
        collections.push(encode_object(
            record_id,
            &path,
            0,
            None,
            collection,
            &[],
            &keys,
        )?);
        let Some(members) = collection.as_object() else {
            continue;
        };
        for (ordinal, (key, value)) in members.iter().enumerate() {
            let item_path = join_pointer(&path, key);
            match name {
                "symbol_results" => {
                    results.push(encode_object(
                        record_id,
                        &item_path,
                        ordinal,
                        Some(key),
                        value,
                        SYMBOL_FIELDS,
                        DELEGATED_FIELDS,
                    )?);
                    if let Some(sizing) = value.get("sizing") {
                        let sizing_path = join_pointer(&item_path, "sizing");
                        sizings.push(encode_object(
                            record_id,
                            &sizing_path,
                            ordinal,
                            Some(key),
                            sizing,
                            SIZING_FIELDS,
                            &["value_conversion"],
                        )?);
                        if let Some(conversion) = sizing.get("value_conversion") {
                            conversions.push(encode_object(
                                record_id,
                                &join_pointer(&sizing_path, "value_conversion"),
                                ordinal,
                                Some(key),
                                conversion,
                                CONVERSION_FIELDS,
                                &[],
                            )?);
                        }
                    }
                    if let Some(tick) = value.get("first_tick") {
                        ticks.push(encode_object(
                            record_id,
                            &join_pointer(&item_path, "first_tick"),
                            ordinal,
                            Some(key),
                            tick,
                            TICK_FIELDS,
                            &[],
                        )?);
                    }
                }
                "first_ticks" => ticks.push(encode_object(
                    record_id,
                    &item_path,
                    ordinal,
                    Some(key),
                    value,
                    TICK_FIELDS,
                    &[],
                )?),
                _ => targets.push(encode_object(
                    record_id,
                    &item_path,
                    ordinal,
                    Some(key),
                    &json!({"value":value}),
                    TARGET_FIELDS,
                    &[],
                )?),
            }
        }
    }
    Ok((collections, results, sizings, conversions, ticks, targets))
}

pub(crate) fn write_result_symbols(
    connection: &Connection,
    record_id: i64,
    result: &Value,
) -> Result<(), AnalysisError> {
    let (collections, results, sizings, conversions, ticks, targets) =
        encode_symbols(record_id, result)?;
    super::insert_rows(
        connection,
        "execution_symbol_collection",
        &collections,
        &[
            ("record_id", "integer"),
            ("path", "text"),
            ("ordinal", "integer"),
            ("map_key", "text"),
            ("node_kind", "text"),
            ("invalid_value", "json"),
            ("audit_evidence", "json"),
            ("member_count", "integer"),
        ],
    )?;
    super::insert_rows(
        connection,
        "execution_symbol_result",
        &results,
        &[
            ("record_id", "integer"),
            ("path", "text"),
            ("ordinal", "integer"),
            ("map_key", "text"),
            ("node_kind", "text"),
            ("invalid_value", "json"),
            ("audit_evidence", "json"),
            ("sizing_recorded", "boolean"),
            ("tick_recorded", "boolean"),
            ("target_volume_state", "text"),
            ("final_volume_state", "text"),
            ("symbol", "text"),
            ("algorithm", "text"),
            ("status", "text"),
            ("error", "text"),
            ("technical_detail", "text"),
            ("reason_code", "text"),
            ("outcome", "text"),
            ("outcome_reason", "text"),
            ("target_volume", "number"),
            ("final_volume", "number"),
            ("success", "boolean"),
            ("memory", "json"),
        ],
    )?;
    super::insert_rows(
        connection,
        "execution_symbol_sizing",
        &sizings,
        &[
            ("record_id", "integer"),
            ("path", "text"),
            ("ordinal", "integer"),
            ("map_key", "text"),
            ("node_kind", "text"),
            ("invalid_value", "json"),
            ("audit_evidence", "json"),
            ("conversion_recorded", "boolean"),
            ("symbol", "text"),
            ("sizing_mode", "text"),
            ("status", "text"),
            ("reason_code", "text"),
            ("account_weight", "number"),
            ("equity", "number"),
            ("reference_price", "number"),
            ("unit_multiplier", "number"),
            ("unit_notional", "number"),
            ("target_notional", "number"),
            ("raw_quantity", "number"),
            ("target_quantity", "number"),
            ("current_quantity", "number"),
            ("quantity_step", "number"),
            ("min_quantity", "number"),
            ("min_notional", "number"),
        ],
    )?;
    super::insert_rows(
        connection,
        "execution_symbol_conversion",
        &conversions,
        &[
            ("record_id", "integer"),
            ("path", "text"),
            ("ordinal", "integer"),
            ("map_key", "text"),
            ("node_kind", "text"),
            ("invalid_value", "json"),
            ("audit_evidence", "json"),
            ("price_currency", "text"),
            ("value_currency", "text"),
            ("rate", "number"),
            ("reference", "json"),
        ],
    )?;
    super::insert_rows(
        connection,
        "execution_symbol_tick",
        &ticks,
        &[
            ("record_id", "integer"),
            ("path", "text"),
            ("ordinal", "integer"),
            ("map_key", "text"),
            ("node_kind", "text"),
            ("invalid_value", "json"),
            ("audit_evidence", "json"),
            ("symbol", "text"),
            ("last_price", "number"),
            ("bids", "json"),
            ("asks", "json"),
            ("volume", "number"),
            ("turnover", "number"),
            ("timestamp", "integer"),
            ("update_time", "text"),
            ("timestamp_datetime", "text"),
            ("book_valid", "boolean"),
            ("extra", "json"),
        ],
    )?;
    super::insert_rows(
        connection,
        "execution_symbol_target",
        &targets,
        &[
            ("record_id", "integer"),
            ("path", "text"),
            ("ordinal", "integer"),
            ("map_key", "text"),
            ("node_kind", "text"),
            ("invalid_value", "json"),
            ("audit_evidence", "json"),
            ("value", "number"),
        ],
    )?;
    Ok(())
}

fn decode_object(row: &Map<String, Value>, specs: &[(&str, &str)]) -> Result<Value, AnalysisError> {
    let evidence = row
        .get("audit_evidence")
        .and_then(Value::as_object)
        .ok_or_else(|| {
            facts_error(format!(
                "Invalid symbol mapping at {}/audit_evidence",
                row.get("path").and_then(Value::as_str).unwrap_or("")
            ))
        })?;
    if row.get("node_kind").and_then(Value::as_str) == Some("value") {
        return Ok(row.get("invalid_value").cloned().unwrap_or(Value::Null));
    }
    let mut value = Map::new();
    for (key, _) in specs {
        if let Some(field) = row.get(*key).filter(|value| !value.is_null()) {
            value.insert((*key).into(), field.clone());
        }
    }
    if !evidence.is_empty() {
        value.insert("audit_evidence".into(), Value::Object(evidence.clone()));
    }
    Ok(Value::Object(value))
}

pub(crate) fn needs_attention(outcome: Option<&str>) -> bool {
    matches!(outcome, Some("not_reached" | "blocked"))
}

/// 只读取状态和结论,不展开逐品种的订单、成交、memory 或行情。
pub(crate) fn read_outcome_symbols(
    connection: &Connection,
    record_id: i64,
) -> Result<Value, AnalysisError> {
    let mut statement = connection.prepare("SELECT path,map_key,node_kind,outcome FROM execution_symbol_result WHERE record_id=?1 ORDER BY ordinal").map_err(sql)?;
    let mut cursor = statement.query([record_id]).map_err(sql)?;
    let mut result = Vec::new();
    while let Some(row) = cursor.next().map_err(sql)? {
        let text = |index: usize| -> Result<Option<&str>, AnalysisError> {
            match row.get_ref(index).map_err(sql)? {
                rusqlite::types::ValueRef::Text(bytes) => std::str::from_utf8(bytes)
                    .map(Some)
                    .map_err(|error| facts_error(format!("INVALID_DATA: {error}"))),
                rusqlite::types::ValueRef::Blob(_) => {
                    Err(facts_error("INVALID_DATA: unexpected fact blob"))
                }
                rusqlite::types::ValueRef::Real(n) if !n.is_finite() => {
                    Err(facts_error("INVALID_DATA: nonfinite column"))
                }
                _ => Ok(None),
            }
        };
        let (path, key, kind, outcome) = (text(0)?, text(1)?, text(2)?, text(3)?);
        if kind == Some("object") && needs_attention(outcome) {
            let key = key.ok_or_else(|| {
                facts_error(format!(
                    "Invalid symbol map key at {}",
                    path.unwrap_or_default()
                ))
            })?;
            result.push(json!(key));
        }
    }
    Ok(Value::Array(result))
}

/// 显式加载换算证据并验证已记录汇率子行,不加载完整执行详情。
pub(crate) fn read_sizing_rows(
    connection: &Connection,
    record_id: i64,
) -> Result<Value, AnalysisError> {
    let id = json!(record_id);
    let mut sizings =
        crate::business_detail::load(connection, "execution_symbol_sizing", "record_id", &id)
            .map_err(facts_error)?;
    let conversions =
        crate::business_detail::load(connection, "execution_symbol_conversion", "record_id", &id)
            .map_err(facts_error)?;
    let mut by_path = Map::new();
    for row in conversions {
        let path = row
            .get("path")
            .and_then(Value::as_str)
            .ok_or_else(|| facts_error("Invalid symbol conversion path"))?
            .to_owned();
        if by_path.insert(path.clone(), Value::Object(row)).is_some() {
            return Err(facts_error(format!("Duplicate symbol fact at {path}")));
        }
    }
    sizings.sort_by_key(|row| row.get("ordinal").and_then(Value::as_i64).unwrap_or(0));
    let mut result = Map::new();
    for row in sizings {
        let sizing = decode_object(&row, SIZING_FIELDS)?;
        let Value::Object(mut sizing) = sizing else {
            continue;
        };
        let path = row
            .get("path")
            .and_then(Value::as_str)
            .ok_or_else(|| facts_error("Invalid symbol sizing path"))?;
        let conversion_path = join_pointer(path, "value_conversion");
        let conversion = by_path.get(&conversion_path).and_then(Value::as_object);
        if row
            .get("conversion_recorded")
            .is_some_and(super::encode::is_truthy)
            && conversion.is_none()
        {
            return Err(facts_error(format!(
                "Missing sizing conversion fact at {conversion_path}"
            )));
        }
        if let Some(conversion) = conversion {
            sizing.insert(
                "value_conversion".into(),
                decode_object(conversion, CONVERSION_FIELDS)?,
            );
        }
        let key = row
            .get("map_key")
            .and_then(Value::as_str)
            .ok_or_else(|| facts_error(format!("Invalid symbol map key at {path}")))?;
        result.insert(key.into(), Value::Object(sizing));
    }
    Ok(Value::Object(result))
}
