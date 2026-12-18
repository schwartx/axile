//! 执行终态、冻结输入及历史删除的完整存储操作。

use std::error::Error;
use std::path::Path;

use rusqlite::{params, Connection, ErrorCode};
use serde_json::{json, Map, Value};

use crate::business_facts_ops::{
    self as facts, facts_error, result_extensions, result_head, result_orders, result_symbols,
    result_trades, sql,
};
use crate::error::AnalysisError;

fn integer(request: &Value, name: &str) -> Result<i64, AnalysisError> {
    request
        .get(name)
        .and_then(Value::as_i64)
        .ok_or_else(|| facts_error(format!("缺少或无效的 {name}")))
}

fn text<'a>(request: &'a Value, name: &str) -> Result<&'a str, AnalysisError> {
    request
        .get(name)
        .and_then(Value::as_str)
        .ok_or_else(|| facts_error(format!("缺少或无效的 {name}")))
}

fn optional_text<'a>(request: &'a Value, name: &str) -> Result<Option<&'a str>, AnalysisError> {
    match request.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value)),
        _ => Err(facts_error(format!("无效的 {name}"))),
    }
}

pub fn save_order_recovery(path: &str, request: &Value) -> Result<Value, AnalysisError> {
    let account = integer(request, "account_id")?;
    let execution = text(request, "execution_id")?;
    let symbol = text(request, "symbol")?;
    let kind = text(request, "kind")?;
    let details = &request["details"];
    if !details.is_object() {
        return Err(facts_error("details 必须是对象"));
    }
    let occurred =
        crate::time_us::from_millis(integer(request, "occurred_at_ms")?).map_err(facts_error)?;
    let connection = crate::writer_scope::open_writer(Path::new(path))?;
    crate::writer_scope::immediate(&connection, || {
        if kind == "reconciled" {
            let cursor = details["terminal_cursor"].as_i64().unwrap_or(0);
            let changed: bool = connection.query_row(
                "SELECT EXISTS(SELECT 1 FROM order_recovery_history e WHERE e.account_id=?1 AND e.execution_id=?2
                  AND e.symbol=?3 AND e.id>?4 AND e.kind='terminal'
                  AND json_extract(e.details,'$.order.filled_volume') > COALESCE(
                      (SELECT value FROM json_each(?5) WHERE key=e.order_id),-1))",
                params![account,execution,symbol,cursor,details["reviewed_fills"].to_string()],
                |r| r.get(0),
            ).map_err(sql)?;
            if changed {
                return Ok(Value::Bool(false));
            }
        }
        // 新游标必须排在所有旧审计事实之后，即使交易时钟回拨。
        connection.execute(
            "INSERT INTO order_recovery(id,account_id,execution_id,algorithm,symbol,order_id,kind,details,occurred_at_us)
             VALUES(max(coalesce((SELECT max(id) FROM execution_event),0),coalesce((SELECT max(id) FROM order_recovery),0))+1,
                    ?1,?2,?3,?4,?5,?6,?7,?8)",
            params![account,execution,text(request,"algorithm")?,symbol,optional_text(request,"order_id")?,kind,details.to_string(),occurred],
        ).map_err(sql)?;
        Ok(Value::Bool(true))
    })
}

fn require_account(connection: &Connection, account_id: i64) -> Result<(), AnalysisError> {
    let exists: bool = connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM account WHERE id=?1)",
            [account_id],
            |row| row.get(0),
        )
        .map_err(sql)?;
    if exists {
        Ok(())
    } else {
        Err(AnalysisError::new("ACCOUNT_NOT_FOUND", "账户不存在"))
    }
}

fn record_row(
    connection: &Connection,
    record_id: i64,
) -> Result<Map<String, Value>, AnalysisError> {
    facts_row(connection, "id", &json!(record_id))?.ok_or_else(|| facts_error("执行主记录不存在"))
}

fn facts_row(
    connection: &Connection,
    column: &str,
    identity: &Value,
) -> Result<Option<Map<String, Value>>, AnalysisError> {
    Ok(
        crate::business_detail::load(connection, "executerecord", column, identity)
            .map_err(facts_error)?
            .into_iter()
            .next(),
    )
}

/// 资产和交易证据独立提交。共用一次解码，后续失败不得回滚前一阶段。
pub(crate) fn stage_execution(path: &str, mut request: Value) -> Result<Value, AnalysisError> {
    if !request["raw_result"].is_object() || !request["raw_result"]["success"].is_boolean() {
        return Err(facts_error("缺少暂存交易结果或成功标识"));
    }
    let mut result = request["raw_result"].take();
    request["payload"] = result;
    facts::freeze_execution_after_assets(path, &request)?;
    result = request["payload"].take();
    let mut notification = request["notification"].take();
    if notification.is_object() {
        result["inputs"] = notification["inputs"].take();
        let assets =
            std::mem::replace(&mut result["account_assets"], notification["assets"].take());
        notification["result"] = result;
        let context = crate::notification_context::build(&notification);
        result = notification["result"].take();
        result
            .as_object_mut()
            .expect("validated result")
            .remove("inputs");
        result["account_assets"] = assets;
        result["server_notification_context"] = context.unwrap_or_else(|_| json!({}));
    }
    let notify = result["server_notification_context"].is_object();
    request["is_success"] = json!(i64::from(result["success"] == true));
    request["raw_result"] = result;
    request["stage_only"] = json!(true);
    let record = persist_execution_state(path, &request)?;
    Ok(json!({"record_id": record["id"], "status":record["status"], "server_notification":notify}))
}

/// 首条执行结果、任务终态、补发结算与待发通知在同一事务提交。
pub fn persist_execution_state(path: &str, request: &Value) -> Result<Value, AnalysisError> {
    let connection = crate::storage_connection::open_writer(Path::new(path), false)
        .map_err(execution_write_error)?;
    crate::writer_scope::immediate(&connection, || persist_in(&connection, request))
        .map_err(execution_write_error)
}

pub(crate) fn persist_in(connection: &Connection, request: &Value) -> Result<Value, AnalysisError> {
    let record = if let Some(id) = request.get("staged_id") {
        let id = id.as_i64().ok_or_else(|| facts_error("无效暂存记录"))?;
        let row = record_row(connection, id)?;
        if row.get("execution_id") != request.get("execution_id")
            || row.get("account_id") != request.get("account_id")
        {
            return Err(facts_error("暂存结果不属于本次账户执行"));
        }
        connection
            .execute(
                "UPDATE executerecord SET result_staged=0 WHERE id=?1 AND result_staged=1",
                [id],
            )
            .map_err(sql)?;
        Value::Object(row)
    } else {
        persist_execute_record_in(connection, request)?
    };
    if request["stage_only"] == true {
        return Ok(record);
    }
    if request.get("staged_id").is_none() {
        finalize_staged_result(connection, &record, request)?;
    }
    let record = Value::Object(record_row(connection, record["id"].as_i64().unwrap())?);
    if let Some(execution_id) = record["execution_id"].as_str() {
        let status = record["task_status"]
            .as_str()
            .unwrap_or(if record["is_success"] == 1 {
                "SUCCEEDED"
            } else {
                "FAILED"
            });
        let finished = record["termination_finished_at"]
            .as_str()
            .or(record["created_at"].as_str());
        crate::receipts::finish(
            connection,
            &json!({
                "execution_id": execution_id, "account_id": record["account_id"],
                "status": status, "error": record["display_error"], "finished_at": finished, "now": finished,
                "server_notification": request["server_notification"] == true || request["raw_result"]["server_notification_context"].is_object()
                    || request["raw_result"]["extra"]["server_notification_context"].is_object(),
            }),
        )?;
        if status == "TERMINATED" && record["termination_trigger"] == "timeout" {
            if let Some(context) = request.get("timeout_notification") {
                crate::notifications::enqueue_in_connection(
                    connection,
                    &json!({
                        "id": context["event_id"], "account_id": record["account_id"],
                        "event_type": crate::notifications::EXECUTION_TIMEOUT,
                        "context": context, "created_at": finished,
                    }),
                )?;
            }
        }
    }
    crate::execution_reads::record_status(connection, record.as_object().expect("persisted record"))
}

fn execution_write_error(mut error: AnalysisError) -> AnalysisError {
    let sqlite_code = error
        .source()
        .and_then(|source| source.downcast_ref::<rusqlite::Error>())
        .and_then(rusqlite::Error::sqlite_error_code);
    if matches!(
        sqlite_code,
        Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked)
    ) {
        error.code = "EXECUTION_WRITE_BUSY".into();
    }
    error
}

fn finalize_staged_result(
    connection: &Connection,
    record: &Value,
    request: &Value,
) -> Result<(), AnalysisError> {
    if record["result_staged"] != true && record["result_staged"] != 1 {
        return Ok(());
    }
    let is_success = integer(request, "is_success")?;
    if !matches!(is_success, 0 | 1) {
        return Err(facts_error("执行成功标识必须为 0 或 1"));
    }
    let raw_input = request.get("raw_input").filter(|value| !value.is_null());
    if raw_input.is_some_and(|value| !value.is_object()) {
        return Err(facts_error("执行输入必须是对象"));
    }
    let record_id = record["id"].as_i64().unwrap();
    let raw_result = &request["raw_result"];
    attach_inputs(connection, request, record_id, raw_input, raw_result)?;

    // 只更新终态字段，保留交易线程已冻结的事实。
    let mut fields = result_head::execution_head_values(raw_result, Some(is_success))?;
    let failed = fields["task_status"] == "FAILED";
    fields.retain(|name, _| {
        matches!(
            name.as_str(),
            "task_status" | "result_input_kind" | "result_input_value"
        ) || name.starts_with("termination_")
            || name == "execution_kind" && raw_result.get(name).is_some_and(|v| !v.is_null())
            || name == "display_error" && failed
    });
    crate::time_us::encode_columns("executerecord", &mut fields).map_err(facts_error)?;
    let mut update = String::from("UPDATE executerecord SET result_staged=0,is_success=?");
    let mut values = Vec::with_capacity(fields.len() + 2);
    values.push(rusqlite::types::Value::Integer(is_success));
    for (name, value) in fields {
        update.push_str(&format!(",{name}=?"));
        values.push(match value {
            Value::Null => rusqlite::types::Value::Null,
            Value::Bool(v) => i64::from(v).into(),
            Value::Number(v) => v.as_i64().unwrap_or_default().into(),
            Value::String(v) => v.into(),
            _ => value.to_string().into(),
        });
    }
    update.push_str(" WHERE id=?");
    values.push(record_id.into());
    connection
        .prepare_cached(&update)
        .map_err(sql)?
        .execute(rusqlite::params_from_iter(values))
        .map_err(sql)?;
    connection
        .execute(
            "DELETE FROM execution_termination_cancel_failure WHERE record_id=?1",
            [record_id],
        )
        .map_err(sql)?;
    result_head::write_result_cancellations(connection, record_id, raw_result)?;
    Ok(())
}

fn persist_execute_record_in(
    connection: &Connection,
    request: &Value,
) -> Result<Value, AnalysisError> {
    let account_id = integer(request, "account_id")?;
    let execution_id = optional_text(request, "execution_id")?;
    if let Some(execution_id) = execution_id {
        if let Some(existing) = facts_row(connection, "execution_id", &json!(execution_id))? {
            if existing.get("account_id").and_then(Value::as_i64) != Some(account_id) {
                return Err(facts_error("执行标识属于其他账户"));
            }
            return Ok(Value::Object(existing));
        }
    }
    require_account(connection, account_id)?;
    let created_at = text(request, "created_at")?;
    let is_success = integer(request, "is_success")?;
    if !matches!(is_success, 0 | 1) {
        return Err(facts_error("执行成功标识必须为 0 或 1"));
    }
    let raw_result = request.get("raw_result").unwrap_or(&Value::Null);
    let raw_input = request.get("raw_input").filter(|value| !value.is_null());
    if raw_input.is_some_and(|value| !value.is_object()) {
        return Err(facts_error("执行输入必须是对象"));
    }
    let mut head = result_head::execution_head_values(raw_result, Some(is_success))?;
    head.insert("account_id".into(), json!(account_id));
    head.insert("execution_id".into(), json!(execution_id));
    head.insert("is_success".into(), json!(is_success));
    head.insert("created_at".into(), json!(created_at));
    head.insert("facts_complete".into(), json!(false));

    result_head::insert_execution(connection, &head)?;
    let record_id = connection.last_insert_rowid();
    if request["stage_only"] == true {
        connection
            .execute(
                "UPDATE executerecord SET result_staged=1 WHERE id=?1",
                [record_id],
            )
            .map_err(sql)?;
    }
    let input_id = attach_inputs(connection, request, record_id, raw_input, raw_result)?;
    let root_asset_id = match (input_id, raw_result.as_object()) {
        (Some(input_id), Some(payload))
            if payload.contains_key("account_assets") || is_success == 1 =>
        {
            facts::matching_after_asset(connection, &input_id, payload)?
        }
        _ => None,
    };
    result_head::write_result_cancellations(connection, record_id, raw_result)?;
    if let Some(payload) = raw_result.as_object() {
        result_symbols::write_result_symbols(connection, record_id, raw_result)?;
        crate::asset_ops::write_result_assets(
            connection,
            record_id,
            raw_result,
            root_asset_id.as_deref(),
        )?;
        result_orders::insert_orders(connection, record_id, payload)?;
        result_trades::insert_trades(connection, record_id, payload)?;
    }
    result_extensions::write_result_extensions(connection, record_id, raw_result)?;
    connection
        .execute(
            "UPDATE executerecord SET facts_complete=1 WHERE id=?1",
            [record_id],
        )
        .map_err(sql)?;
    crate::asset_ops::ensure_execution_asset_snapshot(connection, record_id)?;
    if request.get("asset_snapshot_id").is_some() {
        let snapshot_id = integer(request, "asset_snapshot_id")?;
        let inserted = connection
            .execute(
                "INSERT INTO execution_asset_reference(record_id,snapshot_id)
             SELECT e.id,?2 FROM executerecord e WHERE e.id=?1
             AND e.status='NOOP' AND e.reason_code='COMMON.SESSION.CLOSED' AND e.channel_type='ctp'
             AND NOT EXISTS (SELECT 1 FROM business_asset_binding WHERE record_id=e.id)
             AND ?2=(SELECT s.id FROM account_asset_snapshot s
                     JOIN business_asset_snapshot a ON a.asset_id=s.asset_fact_id
                     WHERE s.account_id=e.account_id AND s.created_at_us<=e.created_at_us
                     AND a.observation_valid=1 ORDER BY s.id DESC LIMIT 1)",
                params![record_id, snapshot_id],
            )
            .map_err(sql)?;
        if inserted != 1 {
            return Err(facts_error("休市资产引用必须指向本账户最近的有效快照"));
        }
    }
    Ok(Value::Object(record_row(connection, record_id)?))
}

fn attach_inputs(
    connection: &Connection,
    request: &Value,
    record_id: i64,
    raw_input: Option<&Value>,
    raw_result: &Value,
) -> Result<Option<String>, AnalysisError> {
    let account_id = integer(request, "account_id")?;
    let execution_id = optional_text(request, "execution_id")?;
    let created_at = text(request, "created_at")?;
    let mut input_id = match execution_id {
        Some(execution_id) => facts::find_execution_input(connection, account_id, execution_id)?,
        None => None,
    };
    if input_id.is_none() {
        if let Some(payload) = raw_input {
            input_id = Some(facts::persist_input(
                connection,
                account_id,
                execution_id,
                text(request, "input_id")?,
                payload,
                created_at,
                None,
            )?);
        }
    }
    let result_input_id = match raw_result.get("inputs").filter(|value| value.is_object()) {
        Some(payload) => {
            let same = match input_id.as_deref() {
                Some(input_id) => facts::replay_matches(connection, input_id, payload)?,
                None => false,
            };
            if same {
                input_id.clone()
            } else {
                Some(facts::persist_input(
                    connection,
                    account_id,
                    None,
                    text(request, "result_input_id")?,
                    payload,
                    created_at,
                    execution_id,
                )?)
            }
        }
        None => None,
    };
    connection
        .execute(
            "UPDATE executerecord SET input_id=?1,result_input_id=?2 WHERE id=?3",
            params![input_id, result_input_id, record_id],
        )
        .map_err(sql)?;
    Ok(input_id)
}

/// 账户删除的物理清理由外层事务统一提交。
pub(crate) fn delete_account_executions(
    connection: &Connection,
    account_id: i64,
) -> Result<usize, AnalysisError> {
    connection
        .execute(
            "DELETE FROM account_asset_snapshot WHERE account_id=?1 AND source='execution'",
            [account_id],
        )
        .map_err(sql)?;
    // 清理触发器同时移除结果子表，保留仍被审计引用的冻结输入。
    connection
        .execute(
            "DELETE FROM executerecord WHERE account_id=?1",
            [account_id],
        )
        .map_err(sql)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::performance::{performance, PerformanceRequest, SourceVersionCheck};

    fn record_quantity_history(db: &Connection) {
        for (day, equity, price) in [(1, Some(100.0), 10), (2, None, 11), (3, Some(120.0), 12)] {
            let request = json!({
                "account_id":1, "is_success":1, "execution_id":format!("e{day}"),
                "created_at":format!("2026-01-{day:02}T09:00:00+08:00"),
                "input_id":format!("i{day}"), "raw_input":{"target_mode":"quantity"},
                "raw_result":{
                    "account_assets":{"total_asset":equity,"positions":[]},
                    "first_ticks":{"A":{"last_price":price,"book_valid":true}},
                    "symbol_results":{"A":{"symbol":"A","status":"SUCCEEDED",
                        "sizing":{"sizing_mode":"quantity","status":"SIZED","equity":100,
                                  "target_quantity":2,"unit_multiplier":1}}}
                }
            });
            persist_execute_record_in(db, &request).unwrap();
        }
    }

    #[test]
    fn replay_preserves_missing_equity_and_marks_held_quantity() {
        let db = crate::migrations::test_database();
        record_quantity_history(&db);
        let result = performance(
            &db,
            &PerformanceRequest {
                account_id: 1,
                range: None,
                include_backtest: true,
                include_metadata: false,
                require_observation_facts: true,
                expected_source_version: SourceVersionCheck::Skip,
                backtest_fee_rate: 0.0,
            },
        )
        .unwrap();
        let points = &result["all"]["points"];
        assert!(points[2]["account_return"].is_null());
        assert!(points[3]["account_daily_return"].is_null());
        assert!((points[3]["account_return"].as_f64().unwrap() - 0.2).abs() < 1e-12);
        assert!((points[3]["portfolio_return"].as_f64().unwrap() - 0.04).abs() < 1e-12);
    }
}
