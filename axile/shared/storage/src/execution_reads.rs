//! 执行编排所需的有界证据读取；同一阶段共用只读快照。

use std::path::Path;

use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Map, Value};

use crate::business_facts_ops::{find_execution_input, result_symbols, summary_refs};
use crate::{business_detail, error::AnalysisError, executions, storage_connection};

fn invalid(message: impl Into<String>) -> AnalysisError {
    AnalysisError::new("EXECUTION_READ_ERROR", message.into())
}

fn sql(error: rusqlite::Error) -> AnalysisError {
    invalid(error.to_string())
}

fn text<'a>(request: &'a Value, key: &str) -> Result<&'a str, AnalysisError> {
    request
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| invalid(format!("执行读取字段 {key} 必须是字符串")))
}

fn integer(request: &Value, key: &str) -> Result<i64, AnalysisError> {
    request
        .get(key)
        .and_then(Value::as_i64)
        .ok_or_else(|| invalid(format!("执行读取字段 {key} 必须是整数")))
}

fn record_on(
    connection: &Connection,
    execution_id: &str,
    account_id: Option<i64>,
) -> Result<Option<Map<String, Value>>, AnalysisError> {
    connection
        .query_row(
            "SELECT * FROM executerecord WHERE execution_id=?1
             AND (?2 IS NULL OR account_id=?2) ORDER BY id DESC LIMIT 1",
            params![execution_id, account_id],
            |row| Ok(business_detail::decode(row, "executerecord")),
        )
        .optional()
        .map_err(sql)?
        .transpose()
        .map_err(invalid)
}

pub(crate) fn record_status(
    connection: &Connection,
    record: &Map<String, Value>,
) -> Result<Value, AnalysisError> {
    let status = match record["task_status"].as_str() {
        Some(
            value @ ("QUEUED" | "RUNNING" | "TERMINATING" | "TERMINATED" | "SUCCEEDED" | "FAILED"
            | "SKIPPED" | "PARTIAL"),
        ) => value,
        Some(_) => return Err(invalid("unknown execution task status")),
        None => {
            if record["is_success"] == 1 {
                "SUCCEEDED"
            } else {
                "FAILED"
            }
        }
    };
    let symbols = result_symbols::read_outcome_symbols(
        connection,
        record["id"]
            .as_i64()
            .ok_or_else(|| invalid("执行记录身份无效"))?,
    )?;
    let optional_text = |name: &str| record[name].as_str().filter(|s| !s.trim().is_empty());
    let payload = json!({
        "execution_id":record["execution_id"], "account_id":record["account_id"],
        "execution_kind":record["execution_kind"].as_str().filter(|value| matches!(*value,"rebalance"|"clear_positions")),
        "status":status, "created_at":record["created_at"], "started_at":null,
        "finished_at":record["termination_finished_at"],
        "error":optional_text("display_error"),
        "output_status":optional_text("display_status"),
        "outcome":record["display_outcome"], "outcome_reason":record["display_outcome_reason"],
        "outcome_symbols":symbols, "record_id":record["id"], "is_success":record["is_success"],
        "cancel_requested_at":record["termination_requested_at"], "cancel_reason":record["termination_reason"],
        "terminate_mode":record["termination_mode"].as_str().filter(|value| matches!(*value,"graceful"|"cancel_pending")),
    });
    Ok(payload)
}

pub(crate) fn persisted_status(
    connection: &Connection,
    request: &Value,
) -> Result<Value, AnalysisError> {
    let id = text(request, "execution_id")?;
    let receipt = crate::receipts::get(connection, id)?;
    let active = receipt.as_ref().is_some_and(|value| {
        matches!(
            value["status"].as_str(),
            Some("QUEUED" | "RUNNING" | "TERMINATING")
        )
    });
    let record = if active {
        None
    } else {
        record_on(connection, id, None)?
    };
    let Some(record) = record else {
        return Ok(receipt.map(|value| json!({
            "execution_id":value["execution_id"], "account_id":value["account_id"],
            "execution_kind":value["kind"], "status":value["status"],
            "created_at":value["created_at"], "started_at":value["started_at"],
            "finished_at":value["finished_at"], "error":value["error"],
            "output_status":null, "record_id":null, "is_success":null,
            "cancel_requested_at":value["cancel_requested_at"], "cancel_reason":value["cancel_reason"],
            "terminate_mode":value["terminate_mode"],
        })).unwrap_or(Value::Null));
    };
    let mut payload = record_status(connection, &record)?;
    payload["finished_at"] = record["termination_finished_at"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(Value::from)
        .unwrap_or_else(|| record["created_at"].clone());
    // 结果记录通常在收尾时写入。终态仍沿用受理回执的时间，旧库缺失时保留原值。
    if let Some(value) = &receipt {
        if value["account_id"] != record["account_id"] {
            return Err(invalid("执行回执与结果记录不属于同一账户"));
        }
        for field in ["created_at", "started_at", "finished_at"] {
            if let Some(time) = value[field].as_str().filter(|s| !s.is_empty()) {
                payload[field] = Value::from(time);
            }
        }
    }
    if payload["status"] == "TERMINATED" {
        payload["error"] = Value::Null;
    }
    if payload["status"] == "PARTIAL" {
        if let Some(receipt) = receipt.filter(|value| {
            value["status"] == "FAILED" && value["error"].as_str().is_some_and(|s| !s.is_empty())
        }) {
            payload["status"] = json!("FAILED");
            payload["error"] = receipt["error"].clone();
            payload["output_status"] = json!("FAILED");
        }
    }
    Ok(payload)
}

fn input_target(connection: &Connection, input_id: &str) -> Result<Value, AnalysisError> {
    let (state, count): (String, Option<i64>) = connection
        .query_row(
            "SELECT curr_target_state,curr_target_count FROM execution_input WHERE id=?1",
            [input_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(sql)?
        .ok_or_else(|| invalid("Execution input does not exist"))?;
    if state == "absent" {
        return Ok(json!({"present":false,"target":null}));
    }
    if state == "null" || state == "invalid" {
        return Ok(json!({"present":true,"target":null}));
    }
    let mut statement = connection
        .prepare(
            "SELECT map_key,value FROM execution_input_target
        WHERE input_id=?1 AND role='curr_target' ORDER BY map_key",
        )
        .map_err(sql)?;
    let target = statement
        .query_map([input_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                json!(row.get::<_, Option<f64>>(1)?),
            ))
        })
        .map_err(sql)?
        .collect::<Result<Map<_, _>, _>>()
        .map_err(sql)?;
    if count != Some(target.len() as i64) {
        return Err(invalid("Incomplete frozen target facts"));
    }
    Ok(json!({"present":true,"target":target}))
}

fn sizing_context(connection: &Connection, input_id: &str) -> Result<Value, AnalysisError> {
    connection
        .query_row(
            "SELECT sizing_context_state,long_leverage,short_leverage,weight_precision
        FROM execution_input WHERE id=?1",
            [input_id],
            |row| {
                let state: String = row.get(0)?;
                let mut fields = Map::new();
                if state == "value" {
                    for (index, name) in [
                        (1, "long_leverage"),
                        (2, "short_leverage"),
                        (3, "weight_precision"),
                    ] {
                        if let Some(value) = row.get::<_, Option<f64>>(index)? {
                            fields.insert(name.into(), json!(value));
                        }
                    }
                }
                Ok(Value::Object(fields))
            },
        )
        .optional()
        .map_err(sql)?
        .ok_or_else(|| invalid("Execution input does not exist"))
}

fn last_target(connection: &Connection, request: &Value) -> Result<Value, AnalysisError> {
    let input: Option<Option<String>> = connection
        .query_row(
            "SELECT r.input_id FROM (
                 SELECT input_id,execution_id FROM executerecord
                 WHERE account_id=?1 AND is_success=1 AND result_staged=0 ORDER BY id DESC LIMIT 1
             ) r JOIN target_weight_snapshot s ON s.execution_id=r.execution_id AND s.account_id=?1
             JOIN account a ON a.id=?1 AND a.portfolio_id=s.portfolio_id
             WHERE s.target_mode=?2",
            params![
                integer(request, "account_id")?,
                text(request, "target_mode")?
            ],
            |row| row.get(0),
        )
        .optional()
        .map_err(sql)?;
    match input.flatten() {
        Some(input_id) => input_target(connection, &input_id),
        None => Ok(json!({"present":false,"target":null})),
    }
}

pub(crate) fn target_sizing_on(
    connection: &Connection,
    execution_id: &str,
    account_id: Option<i64>,
) -> Result<Value, AnalysisError> {
    let record: Option<(i64, Option<String>)> = if account_id.is_some() {
        connection
            .query_row(
                "SELECT id,input_id FROM executerecord WHERE execution_id=?1 AND account_id=?2
                 ORDER BY id DESC LIMIT 1",
                params![execution_id, account_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(sql)?
    } else {
        None
    };
    let mut statement = connection
        .prepare(
            "SELECT lower(artifact_type),schema_version FROM execution_artifact
             WHERE execution_id=?1 AND lower(artifact_type)='target_snapshot'",
        )
        .map_err(sql)?;
    let versions = statement
        .query_map([execution_id], |row| {
            Ok((row.get::<_, String>(0)?, json!(row.get::<_, i64>(1)?)))
        })
        .map_err(sql)?
        .collect::<Result<Map<_, _>, _>>()
        .map_err(sql)?;
    let mut input_id =
        summary_refs::read_artifact_input_id(connection, execution_id, "targets", account_id)?;
    if input_id.is_none() {
        input_id = record.as_ref().and_then(|(_, input_id)| input_id.clone());
    }
    if input_id.is_none() {
        if let Some(account_id) = account_id {
            input_id = find_execution_input(connection, account_id, execution_id)?;
        }
    }
    let target_context = match &input_id {
        Some(input_id) => sizing_context(connection, input_id)?,
        None => json!({}),
    };
    let record_id = record.as_ref().map(|(id, _)| *id);
    let sizings = match record_id {
        Some(record_id) => business_detail::read_sizing_rows(connection, record_id)
            .map_err(crate::business_facts_ops::facts_error)?,
        None => json!({}),
    };
    Ok(
        json!({"artifact_versions": versions, "record_id": record_id, "input_id": input_id,
        "target_context": target_context, "sizings": sizings}),
    )
}

fn read_on(connection: &Connection, request: &Value) -> Result<Value, AnalysisError> {
    match text(request, "op")? {
        op @ ("detail" | "view") => {
            let execution_id = text(request, "execution_id")?;
            let account_id = integer(request, "account_id")?;
            let Some(record) = record_on(connection, execution_id, Some(account_id))? else {
                return Ok(Value::Null);
            };
            let id = record["id"]
                .as_i64()
                .ok_or_else(|| invalid("invalid record id"))?;
            let mut detail = if op == "view" {
                // 视图只需冻结事实，完整记录的品种、成交摘要留给 detail。
                executions::account_exists(connection, account_id).map_err(invalid)?;
                executions::require_complete(id, record["facts_complete"] == true)
                    .map_err(invalid)?;
                business_detail::read(connection, account_id, id)
            } else {
                executions::detail(connection, account_id, id)
            }
            .map_err(invalid)?;
            let artifact = connection.query_row("SELECT content FROM execution_artifact WHERE execution_id=?1 AND upper(artifact_type)='ACCOUNT_SNAPSHOT_BEFORE'", [execution_id], |r| r.get::<_,String>(0)).optional().map_err(sql)?;
            if let Some(content) = artifact {
                let content: Value =
                    serde_json::from_str(&content).map_err(|e| invalid(e.to_string()))?;
                let artifact = json!({"execution_id":execution_id,"artifact_type":"account_snapshot_before","content":content});
                detail["before_account_assets"] = summary_refs::resolve_artifact_content(
                    connection,
                    &artifact,
                    Some(account_id),
                )?["account_assets"]
                    .clone();
            } else if let Some(input) = record["input_id"].as_str() {
                let observations =
                    crate::asset_ops::read_input_asset_observations(connection, input)?;
                if let Some(before) = observations
                    .as_array()
                    .into_iter()
                    .flatten()
                    .find(|row| row["path"] == "/before_account_assets")
                {
                    detail["before_account_assets"] = before["account_assets"].clone();
                }
            }
            let mut view = crate::execution_view::from_facts(
                &detail["result"],
                &detail["before_account_assets"],
                &detail["input"],
            );
            // 终止回执可以没有事件，也可能晚于执行器的品种结果。只在任务已终止时补充终态证据。
            if record["task_status"] == "TERMINATED" {
                view["task_status"] = json!("TERMINATED");
                view["termination"] = json!({
                    "reason": record["termination_reason"],
                    "trigger": record["termination_trigger"],
                    "mode": record["termination_mode"],
                    "forced": record["termination_forced"],
                    "cancel_unconfirmed": record["termination_cancel_unconfirmed"],
                });
            }
            if op == "view" {
                return Ok(view);
            }
            detail["view"] = view;
            Ok(detail)
        }
        "status" => persisted_status(connection, request),
        "target_sizing" => target_sizing_on(
            connection,
            text(request, "execution_id")?,
            match request.get("account_id") {
                None | Some(Value::Null) => None,
                Some(_) => Some(integer(request, "account_id")?),
            },
        ),
        "last_target" => last_target(connection, request),
        _ => Err(invalid("未知执行读取阶段")),
    }
}

pub fn execution_read(path: &str, request: &Value) -> Result<Value, AnalysisError> {
    let mut connection = storage_connection::open_reader(Path::new(path))?;
    let transaction = connection.transaction().map_err(sql)?;
    read_on(&transaction, request)
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ExecutionLinks {
    account_id: i64,
    identities: Vec<(String, String)>,
}

/// 一次快照内按账户和完整订单身份查最新执行关联。
pub fn order_execution_links(path: &str, request: &Value) -> Result<Value, AnalysisError> {
    let request: ExecutionLinks = serde_json::from_value(request.clone())
        .map_err(|error| AnalysisError::new("INVALID_REQUEST", error.to_string()))?;
    Ok(json!(account_order_links(
        path,
        request.account_id,
        &request.identities
    )?))
}

pub fn account_order_links(
    path: &str,
    account_id: i64,
    identities: &[(String, String)],
) -> Result<Vec<(String, String, Option<String>)>, AnalysisError> {
    if account_id < 1 {
        return Err(AnalysisError::new(
            "INVALID_REQUEST",
            "account_id 必须为正整数",
        ));
    }
    let connection = storage_connection::open_reader(Path::new(path))?;
    execution_links(&connection, account_id, identities, false)
}

pub(crate) fn execution_links(
    connection: &Connection,
    account: i64,
    identities: &[(String, String)],
    unique: bool,
) -> Result<Vec<(String, String, Option<String>)>, AnalysisError> {
    if identities.is_empty() {
        return Ok(Vec::new());
    }
    let mut statement = connection
        .prepare(
            "WITH wanted(symbol,order_id) AS (
                SELECT json_extract(value,'$[0]'),json_extract(value,'$[1]') FROM json_each(?2)
             ), links(symbol,order_id,execution_id,observed,id) AS (
                SELECT symbol,order_id,execution_id,ts_persisted_us,id FROM execution_event
                WHERE account_id=?1 AND (symbol,order_id) IN wanted
                UNION ALL
                SELECT o.symbol,CAST(json_extract(o.order_id,'$') AS TEXT),r.execution_id,r.created_at_us,r.id
                FROM execution_order o JOIN executerecord r ON r.id=o.record_id
                WHERE r.account_id=?1 AND r.execution_id IS NOT NULL
                  AND (o.symbol,CAST(json_extract(o.order_id,'$') AS TEXT)) IN wanted
                UNION ALL
                SELECT json_extract(data,'$.symbol'),json_extract(data,'$.order_id'),
                       json_extract(data,'$.execution_id'),occurred_at_us,rowid FROM order_submission
                WHERE account_id=?1 AND json_type(data,'$.execution_id')='text'
                  AND (json_extract(data,'$.symbol'),json_extract(data,'$.order_id')) IN wanted
             ), ranked AS (
                SELECT *,row_number() OVER (PARTITION BY symbol,order_id ORDER BY observed DESC,id DESC) AS rank FROM links
             ) SELECT symbol,order_id,execution_id FROM ranked WHERE rank=1
                AND (NOT ?3 OR (symbol,order_id) IN (SELECT symbol,order_id FROM links GROUP BY symbol,order_id HAVING count(DISTINCT execution_id)=1))
                ORDER BY id DESC",
        )
        .map_err(sql)?;
    let rows = statement
        .query_map(
            params![
                account,
                serde_json::to_string(identities).expect("identities are serializable"),
                unique
            ],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            },
        )
        .map_err(sql)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(sql)?;
    Ok(rows)
}
