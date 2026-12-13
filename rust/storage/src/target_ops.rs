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
    for field in ["signal_quantities", "sizing_prices", "reference_quotes"] {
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

/// 复用调用方事务；组合试跑与执行终态可以一起保存快照及明细。
pub(crate) fn append_target_snapshot(
    connection: &Connection,
    request: &Value,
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
        row["snapshot_id"] = json!(id);
        row["value"] = json!(row["value"].as_f64());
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
    let mut view = json!({"target_mode": mode,"id": id, "portfolio_id": portfolio_id, "account_id": account_id,
        "source": source, "execution_id": execution_id, "calculated_at": calculated_at});
    view.as_object_mut()
        .expect("snapshot identity")
        .extend(decode_snapshot_weights(&columns, &rows)?);
    Ok(view)
}

fn latest(
    connection: &Connection,
    condition: &str,
    parameters: &[i64],
) -> Result<Option<Value>, AnalysisError> {
    let query = format!("SELECT {HEAD_COLUMNS} FROM target_weight_snapshot WHERE {condition} ORDER BY id DESC LIMIT 1");
    let head = connection
        .query_row(&query, rusqlite::params_from_iter(parameters), head)
        .optional()
        .map_err(sql)?;
    Ok(views(connection, head.into_iter().collect())?.pop())
}

fn execution_target_snapshot(
    connection: &Connection,
    execution_id: &str,
) -> Result<Option<Value>, AnalysisError> {
    let stored = connection
        .query_row(
            &format!("SELECT {HEAD_COLUMNS} FROM target_weight_snapshot WHERE execution_id=?1"),
            [execution_id],
            head,
        )
        .optional()
        .map_err(sql)?;
    Ok(views(connection, stored.into_iter().collect())?.pop())
}

pub(crate) fn latest_portfolio_target_snapshot(
    connection: &Connection,
    portfolio_id: i64,
) -> Result<Option<Value>, AnalysisError> {
    latest(
        connection,
        "portfolio_id=?1 AND raw_weights_kind NOT IN ('null','missing')",
        &[portfolio_id],
    )
}

pub(crate) fn latest_account_target_snapshot(
    connection: &Connection,
    account_id: i64,
    portfolio_id: i64,
) -> Result<Option<Value>, AnalysisError> {
    latest(
        connection,
        "account_id=?1 AND portfolio_id=?2 AND normalized_weights_kind NOT IN ('null','missing')",
        &[account_id, portfolio_id],
    )
}

pub(crate) fn previous_account_target_snapshots(
    connection: &Connection,
    account_id: i64,
    portfolio_id: i64,
    before_id: i64,
    limit: i64,
) -> Result<Vec<Value>, AnalysisError> {
    let query = format!("SELECT {HEAD_COLUMNS} FROM target_weight_snapshot WHERE account_id=?1 AND portfolio_id=?2 AND normalized_weights_kind NOT IN ('null','missing') AND execution_id IS NOT NULL AND id<?3 ORDER BY id DESC LIMIT ?4");
    let mut statement = connection.prepare(&query).map_err(sql)?;
    let heads = statement
        .query_map(params![account_id, portfolio_id, before_id, limit], head)
        .map_err(sql)?
        .collect::<Result<_, _>>()
        .map_err(sql)?;
    views(connection, heads)
}

fn sizing_complete(snapshot: &Value, evidence: &Value) -> bool {
    if snapshot["source"] != "execution" || evidence["record_id"].is_null() {
        return false;
    }
    let Some(weights) = snapshot["normalized_weights"].as_object() else {
        return false;
    };
    let Some(rows) = evidence["sizings"].as_object() else {
        return false;
    };
    if rows.is_empty() && !weights.is_empty() {
        return false;
    }
    let mode = snapshot["target_mode"].as_str().unwrap_or("weight");
    weights
        .iter()
        .all(|(key, value)| value.as_f64().is_some_and(f64::is_finite) && rows.contains_key(key))
        && rows
            .values()
            .all(|row| crate::target_view::ready_row(row, mode))
        && snapshot.get("audit_evidence").is_none()
}

fn target_history(
    connection: &Connection,
    account_id: i64,
    snapshot: &Value,
) -> Result<Vec<Value>, AnalysisError> {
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
                account_id,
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

fn account_bundle(connection: &Connection, snapshot: Value) -> Result<Value, AnalysisError> {
    if snapshot.is_null() {
        return Ok(json!({"snapshot":null,"previous":[],"executions":{}}));
    }
    let account_id = integer(&snapshot, "account_id")?;
    let mut executions = Map::new();
    let mut load_history = snapshot["normalized_weights"]
        .as_object()
        .is_some_and(|weights| !weights.is_empty());
    if let Some(execution_id) = snapshot["execution_id"].as_str() {
        let evidence =
            crate::execution_reads::target_sizing_on(connection, execution_id, Some(account_id))?;
        let inflight = evidence["record_id"].is_null()
            && (!evidence["input_id"].is_null()
                || evidence["artifact_versions"]["target_snapshot"]
                    .as_i64()
                    .is_some_and(|version| version >= 2));
        load_history = !inflight && !sizing_complete(&snapshot, &evidence);
        executions.insert(execution_id.into(), evidence);
    }
    let candidates = if load_history {
        target_history(connection, account_id, &snapshot)?
    } else {
        Vec::new()
    };
    let mut previous = Vec::new();
    for prior in candidates {
        let execution_id = text(&prior, "execution_id")?;
        let evidence =
            crate::execution_reads::target_sizing_on(connection, execution_id, Some(account_id))?;
        // 原始证据包保留该快照之前的候选，供使用别名的调用方自行比较。
        let complete_match = prior["normalized_weights"] == snapshot["normalized_weights"]
            && sizing_complete(&prior, &evidence);
        executions.insert(execution_id.into(), evidence);
        previous.push(prior);
        if complete_match {
            break;
        }
    }
    Ok(json!({"snapshot":snapshot,"previous":previous,"executions":executions}))
}

/// 调用方在同一读事务内批量获取目标及冻结换算证据，不重建执行结果。
pub(crate) fn account_evidence_on(
    connection: &Connection,
    pairs: &Value,
) -> Result<Value, AnalysisError> {
    map_account_targets(connection, pairs, |_, snapshot| {
        account_bundle(connection, snapshot.clone())
    })
    .map(Value::Object)
}

pub(crate) fn account_targets_on<'a>(
    connection: &Connection,
    pairs: &Value,
    canonicalize: Option<&crate::target_view::Canonicalize<'_>>,
    channel: impl Fn(i64) -> &'a str,
) -> Result<Map<String, Value>, AnalysisError> {
    map_account_targets(connection, pairs, |account_id, snapshot| {
        crate::target_view::project(
            snapshot,
            channel(account_id),
            canonicalize,
            || {
                if snapshot["execution_id"].is_null()
                    && snapshot["normalized_weights"]
                        .as_object()
                        .is_some_and(Map::is_empty)
                {
                    return Ok(Vec::new());
                }
                target_history(connection, account_id, snapshot)
            },
            |execution| {
                crate::execution_reads::target_sizing_on(connection, execution, Some(account_id))
            },
        )
    })
}

fn map_account_targets(
    connection: &Connection,
    pairs: &Value,
    mut project: impl FnMut(i64, &Value) -> Result<Value, AnalysisError>,
) -> Result<Map<String, Value>, AnalysisError> {
    let pairs = pairs
        .as_array()
        .ok_or_else(|| invalid("pairs 必须是数组"))?;
    let mut seen = std::collections::HashSet::new();
    for pair in pairs {
        let account_id = integer(pair, "account_id")?;
        integer(pair, "portfolio_id")?;
        optional_integer(pair, "snapshot_id")?;
        if !seen.insert(account_id) {
            return Err(invalid("pairs 包含重复账户"));
        }
    }
    if pairs.is_empty() {
        return Ok(Map::new());
    }
    let query = format!("WITH pairs AS (SELECT json_extract(value,'$.account_id') AS account_id,
            json_extract(value,'$.portfolio_id') AS portfolio_id,json_extract(value,'$.snapshot_id') AS snapshot_id FROM json_each(?1))
        SELECT {HEAD_COLUMNS} FROM target_weight_snapshot WHERE id IN (
            SELECT COALESCE(p.snapshot_id,(SELECT id FROM target_weight_snapshot
                WHERE account_id=p.account_id AND portfolio_id=p.portfolio_id
                    AND normalized_weights_kind NOT IN ('null','missing') ORDER BY id DESC LIMIT 1)) FROM pairs p)");
    let mut statement = connection.prepare(&query).map_err(sql)?;
    let heads = statement
        .query_map([json!(pairs).to_string()], head)
        .map_err(sql)?
        .collect::<Result<_, _>>()
        .map_err(sql)?;
    let snapshots = views(connection, heads)?;
    let mut result = Map::new();
    for pair in pairs {
        let selected = match optional_integer(pair, "snapshot_id")? {
            Some(id) => Some(
                snapshots
                    .iter()
                    .find(|snapshot| snapshot["id"] == id)
                    .filter(|snapshot| {
                        snapshot["account_id"] == pair["account_id"]
                            && snapshot["portfolio_id"] == pair["portfolio_id"]
                    })
                    .ok_or_else(|| invalid("目标快照不存在或不属于请求账户及组合"))?,
            ),
            None => snapshots.iter().find(|snapshot| {
                snapshot["account_id"] == pair["account_id"]
                    && snapshot["portfolio_id"] == pair["portfolio_id"]
            }),
        };
        let account_id = integer(pair, "account_id")?;
        result.insert(
            account_id.to_string(),
            project(account_id, selected.unwrap_or(&Value::Null))?,
        );
    }
    Ok(result)
}

fn signal_exists(
    connection: &Connection,
    account_id: i64,
    event_id: &str,
) -> Result<bool, AnalysisError> {
    connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM notification_event WHERE id=?1 AND account_id=?2 AND event_type='signal.calculated')",
        params![event_id, account_id],
        |row| row.get(0),
    ).map_err(sql)
}

fn commit_signal(connection: &Connection, request: &Value) -> Result<Value, AnalysisError> {
    let account_id = integer(request, "account_id")?;
    let portfolio_id = integer(request, "portfolio_id")?;
    let event_id = text(&request["notification"], "id")?;
    let step_id = request["supplement_step_id"].as_str();
    let exists = signal_exists(connection, account_id, event_id)?;
    if exists && step_id.is_none() {
        return Ok(Value::Null);
    }
    crate::accounts::ensure_current_on(connection, account_id)?;
    let account =
        crate::accounts::load_on(connection, account_id)?.ok_or_else(|| invalid("账户不存在"))?;
    if account["trade_channel"] != crate::accounts::SIGNAL_CHANNEL
        || (request["notification"]["context"]["execution"]["trigger_source"] != "manual"
            && account["is_started"] != true)
        || account["portfolio_id"] != portfolio_id
        || account["runtime_sync"]["revision"] != request["revision"]
    {
        return Err(invalid("信号账户配置已变化"));
    }
    let at = text(request, "calculated_at")?;
    let mut event = request["notification"].clone();
    if let Some(step_id) = step_id {
        let scheduled_at = text(&event["context"], "scheduled_at")?;
        let supplement = crate::supplements::finish_signal_step(
            connection,
            step_id,
            account_id,
            scheduled_at,
            at,
        )?;
        if exists {
            return Ok(Value::Null);
        }
        event["context"]["execution"]["supplements"] = json!([supplement]);
    }
    if request["raw_weights"].is_object() {
        event["context"]["targets"]["previous"] =
            crate::notifications::previous_signal_targets(connection, account_id)?;
        let snapshot = append_target_snapshot(connection, request)?;
        let assets = crate::asset_ops::write_manual_snapshot(connection, account_id, at, request)?;
        event["context"]["target_snapshot_id"] = snapshot["id"].clone();
        event["context"]["asset_snapshot_id"] = assets["id"].clone();
    }
    crate::notifications::enqueue_in_connection(connection, &event)
}

/// 独立追加拥有一次写事务；读取在同一个只读快照内加载头和明细。
pub fn target_operation(path: &str, request: &Value) -> Result<Value, AnalysisError> {
    let operation = text(request, "op")?;
    if operation == "append" {
        let connection = writer_scope::open_writer(Path::new(path))?;
        return writer_scope::immediate(&connection, || {
            append_target_snapshot(&connection, request)
        });
    }
    if operation == "signal_commit" {
        let connection = writer_scope::open_writer(Path::new(path))?;
        return writer_scope::immediate(&connection, || commit_signal(&connection, request));
    }
    let connection = crate::storage_connection::open_reader(Path::new(path))?;
    connection.execute_batch("BEGIN DEFERRED;").map_err(sql)?;
    match operation {
        "signal_exists" => Ok(json!(signal_exists(
            &connection,
            integer(request, "account_id")?,
            text(request, "event_id")?,
        )?)),
        "account_evidence" => account_evidence_on(&connection, &request["pairs"]),
        "execution" => Ok(
            execution_target_snapshot(&connection, text(request, "execution_id")?)?
                .unwrap_or(Value::Null),
        ),
        "latest_account" => Ok(latest_account_target_snapshot(
            &connection,
            integer(request, "account_id")?,
            integer(request, "portfolio_id")?,
        )?
        .unwrap_or(Value::Null)),
        "previous_account" => Ok(Value::Array(previous_account_target_snapshots(
            &connection,
            integer(request, "account_id")?,
            integer(request, "portfolio_id")?,
            integer(request, "before_id")?,
            optional_integer(request, "limit")?.unwrap_or(50),
        )?)),
        _ => Err(invalid("未知目标权重快照操作")),
    }
}
