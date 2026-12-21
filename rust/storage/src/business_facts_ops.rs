//! Operation-level ownership of execution business-fact SQLite transactions.
//!
//! Python passes one complete business request (sanitized payloads, generated
//! identities, created_at); this module owns the whole BEGIN IMMEDIATE
//! transaction: equivalence checks, fact encoding and row inserts. Error
//! messages stay identical to the previous Python ValueError contract.

use std::path::Path;

use rusqlite::{types::Value as SqlValue, Connection, OptionalExtension};
use serde_json::{json, Map, Value};

use crate::error::AnalysisError;
use crate::storage_connection::ConnectionLease;
use crate::writer_scope;

pub(crate) mod encode;
pub(crate) mod result_extensions;
pub(crate) mod result_head;
pub(crate) mod result_orders;
pub(crate) mod result_symbols;
pub(crate) mod result_trades;
pub(crate) mod summary_refs;

use encode::{
    canonical_input, encode_input_after_assets, encode_input_assets, encode_inputs, py_eq,
};

pub(crate) fn facts_error(message: impl Into<String>) -> AnalysisError {
    AnalysisError::new("BUSINESS_FACTS", message.into())
}

pub(crate) fn sql(error: rusqlite::Error) -> AnalysisError {
    AnalysisError::caused_by("BUSINESS_FACTS_SQL", error)
}

/// 事实替换保留关闭外键约束的既有策略，清理由数据库触发器执行。
fn open_connection(path: &str) -> Result<ConnectionLease, AnalysisError> {
    crate::storage_connection::open_writer(Path::new(path), false)
}

/// 在同一事务中冻结执行前输入与观测。
pub fn freeze_execution_input(path: &str, request: &Value) -> Result<Value, AnalysisError> {
    if request.get("audit_payload").is_some() || request.get("audit_input_id").is_some() {
        return Err(facts_error("执行前双审计输入写入协议已停用"));
    }
    let account_id = request
        .get("account_id")
        .and_then(Value::as_i64)
        .ok_or_else(|| facts_error("缺少账户身份"))?;
    let execution_id = request
        .get("execution_id")
        .and_then(Value::as_str)
        .ok_or_else(|| facts_error("缺少执行标识"))?;
    let input_id = request
        .get("input_id")
        .and_then(Value::as_str)
        .ok_or_else(|| facts_error("缺少输入标识"))?;
    let created_at = request
        .get("created_at")
        .and_then(Value::as_str)
        .ok_or_else(|| facts_error("缺少创建时间"))?;
    let payload = request.get("payload").unwrap_or(&Value::Null);
    let before_assets = request
        .get("before_assets")
        .filter(|value| !value.is_null());
    let connection = open_connection(path)?;
    writer_scope::immediate(&connection, || {
        let input_id = persist_input(
            &connection,
            account_id,
            Some(execution_id),
            input_id,
            payload,
            created_at,
            None,
        )?;
        if let Some(before) = before_assets {
            persist_before_assets(&connection, &input_id, before)?;
        }
        Ok(json!({"input_id": input_id}))
    })
}

/// 在 worker 回传前冻结执行后资产观测;没有观测时返回 null。
pub fn freeze_execution_after_assets(path: &str, request: &Value) -> Result<Value, AnalysisError> {
    let account_id = request
        .get("account_id")
        .and_then(Value::as_i64)
        .ok_or_else(|| facts_error("缺少账户身份"))?;
    let execution_id = request
        .get("execution_id")
        .and_then(Value::as_str)
        .ok_or_else(|| facts_error("缺少执行标识"))?;
    let payload = request
        .get("payload")
        .and_then(Value::as_object)
        .ok_or_else(|| facts_error("执行后观测必须是对象"))?;
    let connection = open_connection(path)?;
    writer_scope::immediate(&connection, || {
        let input_id = find_execution_input(&connection, account_id, execution_id)?
            .ok_or_else(|| facts_error("执行后资产观测缺少已冻结输入"))?;
        if !payload.contains_key("account_assets") {
            return Ok(Value::Null);
        }
        if let Some(existing) = matching_after_asset(&connection, &input_id, payload)? {
            return Ok(json!({"input_id": input_id, "asset_id": existing}));
        }
        let batch = encode_input_after_assets(&input_id, payload).map_err(facts_error)?;
        crate::asset_ops::write_observation(&connection, &batch)?;
        Ok(json!({"input_id": input_id, "asset_id": batch.root["asset_id"]}))
    })
}

pub(crate) fn persist_input(
    connection: &Connection,
    account_id: i64,
    execution_id: Option<&str>,
    input_id: &str,
    payload: &Value,
    created_at: &str,
    owner_execution_id: Option<&str>,
) -> Result<String, AnalysisError> {
    if let (Some(execution), Some(owner)) = (execution_id, owner_execution_id) {
        if execution != owner {
            return Err(facts_error(
                "Execution input primary identity and owner differ",
            ));
        }
    }
    let owner = owner_execution_id.or(execution_id);
    if let Some(execution) = execution_id {
        if let Some(existing) = find_execution_input(connection, account_id, execution)? {
            if !replay_matches(connection, &existing, payload)? {
                return Err(facts_error(
                    "Execution input replay differs from frozen input",
                ));
            }
            return Ok(existing);
        }
    }
    let batch = encode_inputs(
        input_id,
        payload,
        account_id,
        execution_id,
        created_at,
        owner,
    )
    .map_err(facts_error)?;
    // 写锁内已检查执行标识;唯一约束兜底失败时整个事务回滚。
    write_input(connection, &batch)?;
    Ok(input_id.to_owned())
}

/// 按执行标识定位冻结输入并校验归属;匿名输入的属主由 owner 字段决定。
pub(crate) fn find_execution_input(
    connection: &Connection,
    account_id: i64,
    execution_id: &str,
) -> Result<Option<String>, AnalysisError> {
    let found = connection
        .query_row(
            "SELECT id, account_id, owner_execution_id FROM execution_input WHERE execution_id=?1",
            [execution_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            },
        )
        .optional()
        .map_err(sql)?;
    found
        .map(|(id, stored_account, owner)| {
            if stored_account != account_id {
                return Err(facts_error("Execution input belongs to another account"));
            }
            if owner.as_deref().unwrap_or(execution_id) != execution_id {
                return Err(facts_error("执行输入属于其他执行"));
            }
            Ok(id)
        })
        .transpose()
}

/// 比较已冻结输入与重放输入:两侧都走同一编码-解码口径。
pub(crate) fn replay_matches(
    connection: &Connection,
    input_id: &str,
    payload: &Value,
) -> Result<bool, AnalysisError> {
    let stored = load_input_value(connection, input_id)?;
    Ok(py_eq(
        &stored,
        &canonical_input(payload).map_err(facts_error)?,
    ))
}

pub(crate) fn load_input_value(
    connection: &Connection,
    input_id: &str,
) -> Result<Value, AnalysisError> {
    let id = json!(input_id);
    let head = crate::business_detail::load(connection, "execution_input", "id", &id)
        .map_err(facts_error)?;
    let head = head.first().ok_or_else(|| facts_error("执行输入不存在"))?;
    crate::business_detail::load_input_children(connection, &id, head).map_err(facts_error)
}

fn persist_before_assets(
    connection: &Connection,
    input_id: &str,
    before_assets: &Value,
) -> Result<(), AnalysisError> {
    let existing: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM business_asset_snapshot WHERE input_id=?1",
            [input_id],
            |row| row.get(0),
        )
        .map_err(sql)?;
    if existing == 0 {
        let batch = encode_input_assets(input_id, before_assets).map_err(facts_error)?;
        crate::asset_ops::write_observation(connection, &batch)?;
    }
    Ok(())
}

// 首次冻结的原文保留给前端，终态只校验本次账本观测的业务字段。
fn remove_display_payload(assets: &mut Value) {
    if let Some(row) = assets.as_object_mut() {
        row.remove("raw");
        if let Some(Value::Array(positions)) = row.get_mut("positions") {
            for position in positions.iter_mut().filter_map(Value::as_object_mut) {
                position.remove("raw");
            }
        }
    }
}

pub(crate) fn matching_after_asset(
    connection: &Connection,
    input_id: &str,
    payload: &Map<String, Value>,
) -> Result<Option<String>, AnalysisError> {
    let asset_id = format!("input:{input_id}:/after_account_assets");
    let id = json!(asset_id.clone());
    let roots =
        crate::business_detail::load(connection, "business_asset_snapshot", "asset_id", &id)
            .map_err(facts_error)?;
    let Some(root) = roots.into_iter().next() else {
        return Ok(None);
    };
    let positions =
        crate::business_detail::load(connection, "business_asset_position", "asset_id", &id)
            .map_err(facts_error)?;
    let mut actual = crate::assets::observation_value(&root, &positions).map_err(facts_error)?;
    let incoming = payload
        .get("account_assets")
        .ok_or_else(|| facts_error("已持久化执行后观测，但终态结果缺少 account_assets"))?;
    let mut right = match incoming {
        Value::Object(map) if !map.contains_key("availability") => {
            encode::business_asset_value(incoming).map_err(facts_error)?
        }
        other => other.clone(),
    };
    if let Some(row) = right.as_object_mut() {
        crate::time_us::encode_on(connection, "business_asset_snapshot", row)
            .map_err(facts_error)?;
        crate::time_us::decode_columns("business_asset_snapshot", row).map_err(facts_error)?;
    }
    remove_display_payload(&mut actual);
    remove_display_payload(&mut right);
    if py_eq(&actual, &right) {
        return Ok(Some(asset_id));
    }
    Err(facts_error("终态结果与已持久化执行后资产观测不一致"))
}

/// 使用调用方事务直接写入冻结输入及其目标、名单和计划。
pub(crate) fn write_input(
    connection: &Connection,
    (head, targets, symbols, plans): &encode::InputRows,
) -> Result<(), AnalysisError> {
    let broker = crate::migrations::brokers::column(connection, "execution_input", "channel_type")
        .map_err(sql)?;
    let mut legacy;
    let head = if broker == "channel_type" {
        legacy = head.clone();
        if let Some(value) = legacy.remove("broker_type") {
            legacy.insert(broker.into(), value);
        }
        &legacy
    } else {
        head
    };
    let mut input_fields = vec![
        ("id", "text"),
        ("account_id", "integer"),
        ("execution_id", "text"),
        ("owner_execution_id", "text"),
        ("created_at", "text"),
        ("root_kind", "text"),
        ("root_value", "json"),
        (broker, "text"),
        ("execution_timeout", "integer"),
        ("algorithm", "json"),
        ("symbol_algorithms", "json"),
        ("trade_rules", "json"),
        ("futures_close_policy", "json"),
        ("feishu_key", "json"),
        ("feishu_account", "json"),
        ("extra", "json"),
        ("long_leverage", "number"),
        ("short_leverage", "number"),
        ("weight_precision", "number"),
        ("curr_target_state", "text"),
        ("last_target_state", "text"),
        ("strategy_target_state", "text"),
        ("forbidden_symbols_state", "text"),
        ("risk_symbols_state", "text"),
        ("sizing_context_state", "text"),
        ("quantities_state", "text"),
        ("target_units_state", "text"),
        ("curr_target_count", "integer"),
        ("last_target_count", "integer"),
        ("strategy_target_count", "integer"),
        ("quantities_count", "integer"),
        ("target_units_count", "integer"),
        ("forbidden_symbols_count", "integer"),
        ("risk_symbols_count", "integer"),
        ("audit_evidence", "json"),
    ];
    if head.contains_key("target_mode") {
        input_fields.push(("target_mode", "text"));
    }
    insert_rows(
        connection,
        "execution_input",
        std::slice::from_ref(head),
        &input_fields,
    )?;
    insert_rows(
        connection,
        "execution_input_target",
        targets,
        &[
            ("input_id", "text"),
            ("role", "text"),
            ("map_key", "text"),
            ("value", "number"),
            ("audit_evidence", "json"),
        ],
    )?;
    insert_rows(
        connection,
        "execution_input_symbol",
        symbols,
        &[
            ("input_id", "text"),
            ("role", "text"),
            ("ordinal", "integer"),
            ("value", "text"),
            ("audit_evidence", "json"),
        ],
    )?;
    insert_rows(
        connection,
        "execution_input_plan",
        plans,
        &[
            ("input_id", "text"),
            ("symbol", "text"),
            ("quantity", "number"),
            ("units", "number"),
            ("quantity_state", "text"),
            ("units_state", "text"),
            ("audit_evidence", "json"),
        ],
    )
}

/// 固定表列的事实绑定；JSON 列保留文本 null 与 SQL NULL 的区别。
pub(crate) fn insert_rows(
    connection: &Connection,
    table: &'static str,
    rows: &[Map<String, Value>],
    columns: &[(&str, &str)],
) -> Result<(), AnalysisError> {
    use rusqlite::params_from_iter;
    let Some(first) = rows.first() else {
        return Ok(());
    };
    let encoded_first;
    let (first, columns) = if crate::time_us::columns(table).is_empty() {
        (first, columns)
    } else {
        encoded_first = storage_row(connection, table, first, columns)?;
        (&encoded_first.0, encoded_first.1.as_slice())
    };
    let microseconds = crate::time_us::columns(table)
        .iter()
        .any(|column| columns.iter().any(|(name, _)| *name == column.storage));
    let names = columns
        .iter()
        .map(|(name, _)| format!("\"{name}\""))
        .collect::<Vec<_>>()
        .join(",");
    let marks = vec!["?"; columns.len()].join(",");
    let sql_text = format!("INSERT INTO {table} ({names}) VALUES ({marks})");
    let mut statement = connection.prepare_cached(&sql_text).map_err(sql)?;
    for (index, row) in rows.iter().enumerate() {
        let encoded;
        let row = if index == 0 {
            first
        } else if microseconds {
            let mut value = row.clone();
            crate::time_us::encode_columns(table, &mut value).map_err(facts_error)?;
            encoded = value;
            &encoded
        } else {
            row
        };
        let values = bind_columns(row, columns)?;
        if statement.execute(params_from_iter(values)).map_err(sql)? != 1 {
            return Err(facts_error(format!("{table} 事实与已保存记录冲突")));
        }
    }
    Ok(())
}

/// 事实编码与旧 0033 转换共用入口；只转换最终表中声明的标量时间列。
pub(crate) fn storage_row<'a>(
    connection: &Connection,
    table: &str,
    row: &Map<String, Value>,
    columns: &[(&'a str, &'a str)],
) -> Result<(Map<String, Value>, Vec<(&'a str, &'a str)>), AnalysisError> {
    let mut encoded = row.clone();
    for &(name, _) in columns {
        if let Some(stored) = crate::time_us::storage_name(table, name) {
            if !encoded.contains_key(name) && !encoded.contains_key(stored) {
                encoded.insert(name.into(), Value::Null);
            }
        }
    }
    crate::time_us::encode_on(connection, table, &mut encoded).map_err(facts_error)?;
    let columns = columns
        .iter()
        .map(|&(name, kind)| {
            match crate::time_us::storage_name(table, name)
                .filter(|stored| encoded.contains_key(*stored))
            {
                Some(stored) => (stored, "integer"),
                None => (name, kind),
            }
        })
        .collect();
    Ok((encoded, columns))
}

pub(crate) fn bind_columns(
    row: &Map<String, Value>,
    columns: &[(&str, &str)],
) -> Result<Vec<SqlValue>, AnalysisError> {
    columns
        .iter()
        .map(|(name, kind)| {
            let value = row.get(*name);
            Ok(match *kind {
                "text" => SqlValue::from(value.and_then(Value::as_str).map(str::to_owned)),
                "integer" => SqlValue::from(value.and_then(Value::as_i64)),
                "number" => SqlValue::from(value.and_then(Value::as_f64)),
                "boolean" => SqlValue::from(value.and_then(Value::as_bool)),
                "json" => SqlValue::from(encode::json_text(value)?),
                _ => unreachable!("fixed fact column type"),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frozen_input_keeps_quantity_mode_without_credentials() {
        let payload = json!({
            "account_config":{"secret":1},
            "feishu_key":"live-key",
            "target_mode":"quantity",
            "curr_target":{"XAUUSD":0.015}
        });
        let (head, targets, symbols, plans) =
            encode_inputs("i1", &payload, 7, Some("e1"), "t", None).unwrap();
        assert_eq!(head["feishu_key"], "***");
        let decoded =
            crate::business_detail::decode_input(&head, &targets, &symbols, &plans).unwrap();
        assert!(decoded.get("account_config").is_none());
        assert_eq!(decoded["feishu_key"], "***");
        assert_eq!(decoded["target_mode"], "quantity");
        assert_eq!(decoded["curr_target"]["XAUUSD"], 0.015);
    }
}
