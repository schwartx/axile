//! 执行终态、冻结输入及历史删除的完整存储操作。

use std::error::Error;
use std::path::Path;

use rusqlite::{params, Connection, ErrorCode};
use serde_json::{json, Map, Value};

use crate::business_facts_ops::{
    self as facts, facts_error, result_extensions, result_head, result_orders, result_symbols, sql,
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

/// 资产和交易证据独立提交。复用同一份原生结果，后续失败不得回滚前一阶段。
pub fn stage_execution(path: &str, mut request: Value) -> Result<Value, AnalysisError> {
    if !request["raw_result"].is_object() || !request["raw_result"]["success"].is_boolean() {
        return Err(facts_error("缺少暂存交易结果或成功标识"));
    }
    request["payload"] = request["raw_result"].take();
    facts::freeze_execution_after_assets(path, &request)?;
    request["raw_result"] = request["payload"].take();
    request["is_success"] = json!(i64::from(request["raw_result"]["success"] == true));
    request["stage_only"] = json!(true);
    let record = persist_execution_state(path, &request)?;
    Ok(json!({"record_id": record["id"], "status":record["status"]}))
}

/// 首条执行结果、任务终态、补发结算与待发通知在同一事务提交。
pub fn persist_execution_state(path: &str, request: &Value) -> Result<Value, AnalysisError> {
    await_execution_trades(path, request)?;
    commit_execution_state(path, request)
}

// 成交可能仍在排队，不能占用账户保护组写锁等它。发布底仓时在等待之后再取得交接权。
pub fn await_execution_trades(path: &str, request: &Value) -> Result<(), AnalysisError> {
    if request["stage_only"] != true {
        crate::storage_connection::await_trades(Path::new(path), integer(request, "account_id")?)?;
    }
    Ok(())
}

pub fn commit_execution_state(path: &str, request: &Value) -> Result<Value, AnalysisError> {
    let connection = crate::storage_connection::open_writer(Path::new(path), false)
        .map_err(execution_write_error)?;
    crate::writer_scope::immediate(&connection, || persist_in(&connection, request))
        .map_err(execution_write_error)
}

pub(crate) fn persist_in(connection: &Connection, request: &Value) -> Result<Value, AnalysisError> {
    let mut record = if let Some(id) = request.get("staged_id") {
        let id = id.as_i64().ok_or_else(|| facts_error("无效暂存记录"))?;
        let row = record_row(connection, id)?;
        if row.get("execution_id") != request.get("execution_id")
            || row.get("account_id") != request.get("account_id")
        {
            return Err(facts_error("暂存结果不属于本次账户执行"));
        }
        let finalized = connection
            .execute(
                "UPDATE executerecord SET result_staged=0 WHERE id=?1 AND result_staged=1",
                [id],
            )
            .map_err(sql)?;
        if finalized == 1 {
            for a in request["resident_bases"].as_array().into_iter().flatten() {
                if a["base"]["version"] != request["execution_id"] {
                    return Err(facts_error("增强目标不属于本次调仓"));
                }
                connection.execute("INSERT INTO resident_state(account_id,symbol,owner,assignment) VALUES(?1,?2,?3,?4)
                    ON CONFLICT(account_id,symbol) DO NOTHING",rusqlite::params![integer(request,"account_id")?,a["symbol"].as_str(),a["owner"].as_str(),a.to_string()]).map_err(sql)?;
            }
        }
        Value::Object(row)
    } else if request["stage_only"] != true && crate::receipts::finished(connection, request)? {
        // 准备期补发可能已撤回且没有交易记录，迟到的收尾不能另写一份结果。
        return crate::execution_reads::persisted_status(connection, request);
    } else {
        persist_execute_record_in(connection, request)?
    };
    if request["stage_only"] == true {
        return Ok(record);
    }
    if request.get("staged_id").is_none() && record["result_staged"] == 1 {
        let id = record["id"].as_i64().unwrap();
        finalize_staged_result(connection, id, request)?;
        record = Value::Object(record_row(connection, id)?);
    }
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
                "execution_id": execution_id, "account_id": record["account_id"], "record_id": record["id"],
                "status": status, "error": record["display_error"], "finished_at": finished, "now": finished,
                "notification": request.get("notification"),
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
    record_id: i64,
    request: &Value,
) -> Result<(), AnalysisError> {
    let is_success = integer(request, "is_success")?;
    if !matches!(is_success, 0 | 1) {
        return Err(facts_error("执行成功标识必须为 0 或 1"));
    }
    let raw_input = request.get("raw_input").filter(|value| !value.is_null());
    if raw_input.is_some_and(|value| !value.is_object()) {
        return Err(facts_error("执行输入必须是对象"));
    }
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
            || name.starts_with("display_") && failed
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
    head.insert("result_staged".into(), json!(request["stage_only"] == true));

    result_head::insert_execution(connection, &head)?;
    let record_id = connection.last_insert_rowid();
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
             AND e.status='NOOP' AND e.reason_code='COMMON.SESSION.CLOSED' AND e.broker_type='ctp'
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
    use crate::{analysis, analysis_queue};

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
        let file = tempfile::NamedTempFile::new().unwrap();
        let path = file.path().to_str().unwrap();
        db.execute("VACUUM INTO ?1", [path]).unwrap();
        analysis_queue::enqueue(path, 1, false).unwrap();
        let job = analysis_queue::claim(path, 0.0, "replay").unwrap().unwrap();
        let version = job["source_version"].as_i64().unwrap();
        let request = json!({
            "account_id":1,"expected_source_version":version,
            "claim_token":"replay","computed_at":"2026-01-03T10:00:00+08:00"
        });
        analysis::update(path, &request).unwrap();
        let chart = json!({"account_id":1,"command":"chart","version":version.to_string()});
        let result = analysis::query(path, &chart).unwrap();
        let points = &result["result"]["points"];
        assert!(points[2]["account_return"].is_null());
        assert!(points[3]["account_daily_return"].is_null());
        assert!((points[3]["account_return"].as_f64().unwrap() - 0.2).abs() < 1e-12);
        assert!((points[3]["portfolio_return"].as_f64().unwrap() - 0.04).abs() < 1e-12);
    }
}
