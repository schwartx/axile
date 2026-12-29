//! 目标权重快照及明细的事务写入和显式读取。

use rusqlite::{params, Connection, OptionalExtension, Row};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::path::Path;

use crate::business_facts_ops::encode;
use crate::error::AnalysisError;
use crate::writer_scope;

const ROLES: [&str; 2] = ["raw_weights", "normalized_weights"];
const HEAD_COLUMNS: &str = "id,portfolio_id,account_id,raw_weights_kind,normalized_weights_kind,weights_metadata,source,execution_id,calculated_at_us,target_mode";

fn invalid(message: impl Into<String>) -> AnalysisError {
    AnalysisError::new("TARGET_INVALID", message)
}

fn sql(error: rusqlite::Error) -> AnalysisError {
    AnalysisError::new("TARGET_SQL", error.to_string())
}

fn integer(request: &Value, key: &str) -> Result<i64, AnalysisError> {
    request[key]
        .as_i64()
        .ok_or_else(|| invalid(format!("缺少整数参数 {key}")))
}

fn text<'a>(request: &'a Value, key: &str) -> Result<&'a str, AnalysisError> {
    request[key]
        .as_str()
        .ok_or_else(|| invalid(format!("缺少文本参数 {key}")))
}

fn optional_integer(request: &Value, key: &str) -> Result<Option<i64>, AnalysisError> {
    match request.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(_) => integer(request, key).map(Some),
    }
}

fn optional_text<'a>(request: &'a Value, key: &str) -> Result<Option<&'a str>, AnalysisError> {
    match request.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(_) => text(request, key).map(Some),
    }
}

/// 历史迁移和实时写入共用编码，异常值只进入审计证据。
pub(crate) fn encode_snapshot_weights(
    snapshot_id: i64,
    payload: &Value,
) -> Result<(Value, Vec<Value>), AnalysisError> {
    let payload = payload
        .as_object()
        .ok_or_else(|| invalid("目标权重载荷必须是对象"))?;
    let mut head = Map::new();
    let mut metadata = Map::new();
    let mut rows = Vec::new();
    for role in ROLES {
        let kind = match payload.get(role) {
            None => "missing",
            Some(Value::Null) => "null",
            Some(Value::Object(weights)) => {
                for (key, value) in weights {
                    let valid = encode::valid(value, "number");
                    rows.push(json!({
                        "snapshot_id": snapshot_id, "role": role, "map_key": key,
                        "value": if valid { value.clone() } else { Value::Null },
                        "audit_evidence": if valid { json!({}) } else {
                            json!({"invalid_fields": {"value": value}})
                        },
                    }));
                }
                "mapping"
            }
            Some(value) => {
                metadata.insert(
                    role.into(),
                    json!({"columns": {"value": value}, "audit_evidence": {}}),
                );
                "invalid"
            }
        };
        head.insert(format!("{role}_kind"), json!(kind));
    }
    for field in [
        "signal_quantities",
        "sizing_prices",
        "reference_quotes",
        "sizing_config",
    ] {
        if let Some(values) = payload.get(field).filter(|value| value.is_object()) {
            metadata.insert(field.into(), values.clone());
        }
    }
    if let Some(symbols) = payload
        .get("portfolio_closed_symbols")
        .filter(|value| value.is_array())
    {
        metadata.insert("portfolio_closed_symbols".into(), symbols.clone());
    }
    head.insert("weights_metadata".into(), Value::Object(metadata));
    Ok((Value::Object(head), rows))
}

/// 保留缺失、空值、空映射、异常容器及未规范化的品种键。
pub(crate) fn decode_snapshot_weights(
    head: &Value,
    rows: &[Value],
) -> Result<Map<String, Value>, AnalysisError> {
    let mut result = Map::new();
    let mut invalid_values = Map::<String, Value>::new();
    for role in ROLES {
        let value = match head[format!("{role}_kind")].as_str() {
            Some("missing") => continue,
            Some("null") => Value::Null,
            Some("invalid") => head["weights_metadata"][role]["columns"]
                .get("value")
                .cloned()
                .ok_or_else(|| invalid("缺少目标权重异常证据"))?,
            Some("mapping") => {
                let mut weights = Map::new();
                let mut ordered: Vec<_> = rows.iter().filter(|row| row["role"] == role).collect();
                ordered.sort_by_key(|row| row["map_key"].as_str());
                for row in ordered {
                    let key = text(row, "map_key")?;
                    weights.insert(key.into(), row["value"].clone());
                    let evidence = row["audit_evidence"]
                        .as_object()
                        .ok_or_else(|| invalid("目标权重审计证据必须是对象"))?;
                    if !evidence.is_empty() {
                        invalid_values.entry(role).or_insert_with(|| json!({}))[key] =
                            Value::Object(evidence.clone());
                    }
                }
                Value::Object(weights)
            }
            _ => return Err(invalid("Unknown target weight snapshot container state")),
        };
        result.insert(role.into(), value);
    }
    for field in [
        "signal_quantities",
        "sizing_prices",
        "portfolio_closed_symbols",
        "reference_quotes",
        "sizing_config",
    ] {
        if let Some(values) = head["weights_metadata"].get(field) {
            result.insert(field.into(), values.clone());
        }
    }
    if !invalid_values.is_empty() {
        result.insert(
            "audit_evidence".into(),
            json!({"invalid_target_values": invalid_values}),
        );
    }
    Ok(result)
}

fn json_column(row: &Row<'_>, name: &str) -> rusqlite::Result<Value> {
    let value: String = row.get(name)?;
    serde_json::from_str(&value).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            row.as_ref().column_index(name).unwrap_or(0),
            rusqlite::types::Type::Text,
            Box::new(error),
        )
    })
}

fn head(row: &Row<'_>) -> rusqlite::Result<Value> {
    Ok(json!({
        "target_mode": row.get::<_, String>("target_mode")?,
        "id": row.get::<_, i64>("id")?,
        "portfolio_id": row.get::<_, i64>("portfolio_id")?,
        "account_id": row.get::<_, Option<i64>>("account_id")?,
        "raw_weights_kind": row.get::<_, String>("raw_weights_kind")?,
        "normalized_weights_kind": row.get::<_, String>("normalized_weights_kind")?,
        "weights_metadata": json_column(row, "weights_metadata")?,
        "source": row.get::<_, String>("source")?,
        "execution_id": row.get::<_, Option<String>>("execution_id")?,
        "calculated_at": crate::time_us::read(row, "calculated_at_us")?,
    }))
}

fn snapshot_view(mut head: Value, rows: &[Value]) -> Result<Value, AnalysisError> {
    let weights = decode_snapshot_weights(&head, rows)?;
    let view = head.as_object_mut().expect("snapshot head");
    view.remove("raw_weights_kind");
    view.remove("normalized_weights_kind");
    view.remove("weights_metadata");
    view.extend(weights);
    Ok(head)
}

fn views(connection: &Connection, heads: Vec<Value>) -> Result<Vec<Value>, AnalysisError> {
    if heads.is_empty() {
        return Ok(Vec::new());
    }
    let ids = Value::Array(heads.iter().map(|head| head["id"].clone()).collect()).to_string();
    let mut statement = connection
        .prepare("SELECT snapshot_id,role,map_key,value,audit_evidence FROM target_weight_snapshot_weight WHERE snapshot_id IN (SELECT value FROM json_each(?1)) ORDER BY map_key")
        .map_err(sql)?;
    let rows = statement
        .query_map([ids], |row| {
            let snapshot_id = row.get::<_, i64>(0)?;
            Ok((
                snapshot_id,
                json!({
                    "snapshot_id": snapshot_id,
                    "role": row.get::<_, String>(1)?,
                    "map_key": row.get::<_, String>(2)?,
                    "value": row.get::<_, Option<f64>>(3)?,
                    "audit_evidence": json_column(row, "audit_evidence")?,
                }),
            ))
        })
        .map_err(sql)?;
    let mut children = HashMap::<i64, Vec<Value>>::new();
    for row in rows {
        let (id, row) = row.map_err(sql)?;
        children.entry(id).or_default().push(row);
    }
    heads
        .into_iter()
        .map(|head| {
            let rows = children.remove(&integer(&head, "id")?).unwrap_or_default();
            snapshot_view(head, &rows)
        })
        .collect()
}

/// 组合入口选取最新的在用账户，账户入口只核对指定账户。
pub(crate) fn target_account_on(
    connection: &Connection,
    portfolio_id: i64,
    account_id: Option<i64>,
) -> Result<Option<i64>, AnalysisError> {
    connection
        .query_row(
            "SELECT a.id FROM account a JOIN portfolio p ON p.id=a.portfolio_id
             WHERE p.id=?1 AND p.archived_at_us IS NULL AND a.archived_at_us IS NULL
               AND (?2 IS NULL OR a.id=?2) ORDER BY a.id DESC LIMIT 1",
            params![portfolio_id, account_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(sql)
}

/// 运行时账户写入只需要快照 ID。组合刷新和原生绑定仍返回完整视图。
pub fn append_account_target(path: &str, request: &Value) -> Result<Value, AnalysisError> {
    if request["op"] != "append"
        || request["by_account"] != true
        || request["account_id"].as_i64().is_none()
    {
        return Err(invalid("账户目标缺少账户上下文"));
    }
    append_target(path, request, true)
}

fn append_target(path: &str, request: &Value, id_only: bool) -> Result<Value, AnalysisError> {
    let connection = writer_scope::open_writer(Path::new(path))?;
    writer_scope::immediate(&connection, || {
        append_target_snapshot(&connection, request, id_only)
    })
}

/// 在写入快照和明细的同一事务中核对绑定。
fn append_target_snapshot(
    connection: &Connection,
    request: &Value,
    id_only: bool,
) -> Result<Value, AnalysisError> {
    let portfolio_id = integer(request, "portfolio_id")?;
    let account_id = optional_integer(request, "account_id")?;
    let source = text(request, "source")?;
    let mode = match request.get("target_mode") {
        None => "weight",
        Some(Value::String(mode)) if matches!(mode.as_str(), "weight" | "quantity") => mode,
        _ => return Err(invalid("invalid target_mode")),
    };
    if !matches!(source, "manual" | "execution" | "signal") {
        return Err(invalid("目标权重快照来源无效"));
    }
    let portfolio_refresh = source == "manual" && request["by_account"] == false;
    if source == "manual" {
        let selected = account_id.filter(|_| !portfolio_refresh);
        if target_account_on(connection, portfolio_id, selected)? != account_id {
            return Err(AnalysisError::new(
                "ACCOUNT_CONFLICT",
                "账户与组合的绑定已变化，请重新刷新",
            ));
        }
    }
    let calculated_at_us =
        crate::time_us::parse(text(request, "calculated_at")?).map_err(invalid)?;
    let calculated_at = crate::time_us::format(calculated_at_us).map_err(invalid)?;
    let execution_id = optional_text(request, "execution_id")?;
    let (columns, mut rows) = encode_snapshot_weights(0, request)?;
    connection.execute(
        "INSERT INTO target_weight_snapshot(portfolio_id,account_id,raw_weights_kind,normalized_weights_kind,weights_metadata,source,execution_id,calculated_at_us,target_mode) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
        params![portfolio_id, account_id, text(&columns, "raw_weights_kind")?, text(&columns, "normalized_weights_kind")?, columns["weights_metadata"].to_string(), source, execution_id, calculated_at_us, mode],
    ).map_err(sql)?;
    let id = connection.last_insert_rowid();
    let mut statement = connection.prepare_cached("INSERT INTO target_weight_snapshot_weight(snapshot_id,role,map_key,value,audit_evidence) VALUES (?1,?2,?3,?4,?5)").map_err(sql)?;
    for row in &mut rows {
        if !id_only {
            row["value"] = json!(row["value"].as_f64());
        }
        statement
            .execute(params![
                id,
                text(row, "role")?,
                text(row, "map_key")?,
                row["value"].as_f64(),
                row["audit_evidence"].to_string()
            ])
            .map_err(sql)?;
    }
    if id_only {
        return Ok(json!({"id": id}));
    }
    let mut view = json!({"target_mode": mode,"id": id, "portfolio_id": portfolio_id, "account_id": account_id,
        "source": source, "execution_id": execution_id, "calculated_at": calculated_at});
    view.as_object_mut()
        .expect("snapshot identity")
        .extend(decode_snapshot_weights(&columns, &rows)?);
    if portfolio_refresh {
        return crate::target_view::portfolio(Some(view));
    }
    Ok(view)
}

fn read_snapshot(
    connection: &Connection,
    condition: &str,
    parameters: impl rusqlite::Params,
) -> Result<Option<Value>, AnalysisError> {
    let query = format!("SELECT {HEAD_COLUMNS} FROM target_weight_snapshot WHERE {condition} ORDER BY id DESC LIMIT 1");
    let head = connection
        .query_row(&query, parameters, head)
        .optional()
        .map_err(sql)?;
    Ok(views(connection, head.into_iter().collect())?.pop())
}

pub(crate) fn latest_portfolio_target_snapshot(
    connection: &Connection,
    portfolio_id: i64,
) -> Result<Option<Value>, AnalysisError> {
    read_snapshot(
        connection,
        "portfolio_id=?1 AND raw_weights_kind NOT IN ('null','missing')",
        [portfolio_id],
    )
}

/// 同一读事务中批量取各自最后一次有效来源，与单项查询按同一条件选择。
/// 未计算的组合保留空值，不存在的组合不出现在结果中。
pub(crate) fn latest_portfolio_targets(
    connection: &Connection,
    ids: &[i64],
) -> Result<HashMap<i64, Option<Value>>, AnalysisError> {
    let mut statement = connection
        .prepare(
            "SELECT p.id AS requested_id,t.* FROM portfolio p
         LEFT JOIN target_weight_snapshot t ON t.id=(
            SELECT id FROM target_weight_snapshot
            WHERE portfolio_id=p.id AND raw_weights_kind NOT IN ('null','missing')
            ORDER BY id DESC LIMIT 1)
         WHERE p.id IN (SELECT value FROM json_each(?1))",
        )
        .map_err(sql)?;
    let mut results = HashMap::new();
    let mut heads = Vec::new();
    let mut rows = statement.query([json!(ids).to_string()]).map_err(sql)?;
    while let Some(row) = rows.next().map_err(sql)? {
        results.insert(row.get::<_, i64>("requested_id").map_err(sql)?, None);
        if row.get::<_, Option<i64>>("id").map_err(sql)?.is_some() {
            heads.push(head(row).map_err(sql)?);
        }
    }
    for view in views(connection, heads)? {
        results.insert(integer(&view, "portfolio_id")?, Some(view));
    }
    Ok(results)
}

fn target_history(connection: &Connection, snapshot: &Value) -> Result<Vec<Value>, AnalysisError> {
    let query = format!(
        "SELECT {HEAD_COLUMNS} FROM target_weight_snapshot
        WHERE account_id=?1 AND portfolio_id=?2 AND id<?3 AND target_mode=?4
            AND normalized_weights_kind NOT IN ('null','missing') AND execution_id IS NOT NULL
        ORDER BY id DESC LIMIT 50"
    );
    let mut statement = connection.prepare(&query).map_err(sql)?;
    let heads = statement
        .query_map(
            params![
                integer(snapshot, "account_id")?,
                integer(snapshot, "portfolio_id")?,
                integer(snapshot, "id")?,
                text(snapshot, "target_mode")?
            ],
            head,
        )
        .map_err(sql)?
        .collect::<Result<_, _>>()
        .map_err(sql)?;
    views(connection, heads)
}

pub fn account_target_view(path: &str, request: &Value) -> Result<Value, AnalysisError> {
    if request["snapshot_id"].is_null() {
        return Ok(crate::target_view::empty());
    }
    crate::with_read_snapshot(Path::new(path), |connection| {
        account_target_on(connection, request)
    })
}

fn account_target_on(connection: &Connection, request: &Value) -> Result<Value, AnalysisError> {
    let account_id = integer(request, "account_id")?;
    let snapshot = read_snapshot(
        connection,
        "id=?1 AND account_id=?2 AND portfolio_id=?3",
        [
            integer(request, "snapshot_id")?,
            account_id,
            integer(request, "portfolio_id")?,
        ],
    )?
    .ok_or_else(|| invalid("目标快照不存在或不属于请求账户及组合"))?;
    project_account_target(
        connection,
        &snapshot,
        text(request, "broker_type")?,
        account_id,
    )
}

fn latest_account_snapshot(
    connection: &Connection,
    account_id: i64,
    portfolio_id: i64,
) -> Result<Value, AnalysisError> {
    Ok(read_snapshot(
        connection,
        "account_id=?1 AND portfolio_id=?2 AND normalized_weights_kind NOT IN ('null','missing')",
        [account_id, portfolio_id],
    )?
    .unwrap_or(Value::Null))
}

/// 订阅在同一读事务中使用最新快照的原始报价、休市信息和定量投影。
pub fn latest_account_target(path: &str, request: &Value) -> Result<(Value, Value), AnalysisError> {
    if request["portfolio_id"].is_null() {
        return Ok((Value::Null, crate::target_view::empty()));
    }
    crate::with_read_snapshot(Path::new(path), |connection| {
        let account_id = integer(request, "account_id")?;
        let snapshot =
            latest_account_snapshot(connection, account_id, integer(request, "portfolio_id")?)?;
        let view = project_account_target(
            connection,
            &snapshot,
            text(request, "broker_type")?,
            account_id,
        )?;
        Ok((snapshot, view))
    })
}

fn project_account_target(
    connection: &Connection,
    snapshot: &Value,
    broker_type: &str,
    account_id: i64,
) -> Result<Value, AnalysisError> {
    crate::target_view::project(
        snapshot,
        broker_type,
        || {
            if snapshot["execution_id"].is_null()
                && snapshot["normalized_weights"]
                    .as_object()
                    .is_some_and(Map::is_empty)
            {
                return Ok(Vec::new());
            }
            target_history(connection, snapshot)
        },
        |execution| {
            crate::execution_reads::target_sizing_on(connection, execution, Some(account_id))
        },
    )
}

/// 独立追加拥有一次写事务；读取在同一个只读快照内加载头和明细。
pub fn target_operation(path: &str, request: &Value) -> Result<Value, AnalysisError> {
    let operation = text(request, "op")?;
    if operation == "append" {
        return append_target(path, request, false);
    }
    let connection = crate::storage_connection::open_reader(Path::new(path))?;
    connection.execute_batch("BEGIN DEFERRED;").map_err(sql)?;
    match operation {
        "execution" => Ok(read_snapshot(
            &connection,
            "execution_id=?1",
            [text(request, "execution_id")?],
        )?
        .unwrap_or(Value::Null)),
        "latest_account" => latest_account_snapshot(
            &connection,
            integer(request, "account_id")?,
            integer(request, "portfolio_id")?,
        ),
        "previous_account" => Ok(Value::Array(target_history(&connection, request)?)),
        _ => Err(invalid("未知目标权重快照操作")),
    }
}
