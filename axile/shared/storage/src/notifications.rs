//! 通知 outbox 的短事务与按完成时间更新的摘要。

use std::path::Path;

use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Map, Value};

use crate::error::AnalysisError;
use crate::writer_scope::{immediate, open_writer};

pub(crate) const CONTROL_WARNING: &str = "account_control.warning";
pub(crate) const CONNECTION_FAILURE: &str = "account_connection_failure";
pub(crate) const EXECUTION_TIMEOUT: &str = "execution_timeout";
const UNKNOWN: &str = "服务重启，通知调用结果未知";
const EVENT_COLUMNS: &str =
    "sequence,id,account_id,created_at_us,event_type,context,status,finished_at_us,error";

fn database(error: rusqlite::Error) -> AnalysisError {
    AnalysisError::new("NOTIFICATION_STORE", error.to_string())
}

fn invalid(message: impl Into<String>) -> AnalysisError {
    AnalysisError::new("INVALID_REQUEST", message)
}

fn text<'a>(request: &'a Value, key: &str) -> Result<&'a str, AnalysisError> {
    request[key]
        .as_str()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| invalid(format!("{key} must be nonempty text")))
}

fn id(request: &Value, key: &str) -> Result<i64, AnalysisError> {
    request[key]
        .as_i64()
        .filter(|value| *value > 0)
        .ok_or_else(|| invalid(format!("{key} must be a positive integer")))
}

fn optional_text<'a>(request: &'a Value, key: &str) -> Result<Option<&'a str>, AnalysisError> {
    match &request[key] {
        Value::Null => Ok(None),
        Value::String(value) => Ok(Some(value)),
        _ => Err(invalid(format!("{key} must be text or null"))),
    }
}

fn event_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Value> {
    let raw: String = row.get(5)?;
    let context = crate::json_codec::parse(&raw).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            5,
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::new(std::io::ErrorKind::InvalidData, error)),
        )
    })?;
    let mut event = json!({
        "sequence": row.get::<_, i64>(0)?, "id": row.get::<_, String>(1)?,
        "account_id": row.get::<_, i64>(2)?, "created_at": crate::time_us::read(row, 3)?,
        "event_type": row.get::<_, String>(4)?, "context": null,
        "status": row.get::<_, String>(6)?, "finished_at": crate::time_us::read_optional(row, 7)?,
        "error": row.get::<_, Option<String>>(8)?
    });
    event["context"] = context;
    Ok(event)
}

/// 在执行、补发或控制事实的事务内入队；已冻结的上下文不被覆盖。
pub(crate) fn enqueue_in_connection(
    connection: &Connection,
    request: &Value,
) -> Result<(), AnalysisError> {
    let event_id = text(request, "id")?;
    let account_id = id(request, "account_id")?;
    let event_type = text(request, "event_type")?;
    let created_at = crate::time_us::parse(text(request, "created_at")?).map_err(invalid)?;
    if !request["context"].is_object() {
        return Err(invalid("context must be an object"));
    }
    let inserted = connection
        .execute(
            "INSERT INTO notification_event(id,account_id,created_at_us,event_type,context,status) \
         VALUES (?1,?2,?3,?4,?5,'pending') ON CONFLICT(id) DO NOTHING",
            params![
                event_id,
                account_id,
                created_at,
                event_type,
                request["context"].to_string()
            ],
        )
        .map_err(database)?;
    if inserted == 1 {
        return Ok(());
    }
    let matches = connection
        .query_row(
            "SELECT account_id=?2 AND event_type=?3 FROM notification_event WHERE id=?1",
            params![event_id, account_id, event_type],
            |row| row.get::<_, bool>(0),
        )
        .map_err(database)?;
    if !matches {
        return Err(invalid(
            "notification identity conflicts with the existing event",
        ));
    }
    Ok(())
}

pub fn claim(path: &str, request: &Value) -> Result<Value, AnalysisError> {
    let account_id = id(request, "account_id")?;
    let connection = open_writer(Path::new(path))?;
    immediate(&connection, || {
        let next = connection
            .query_row(
                "SELECT n.sequence,a.name,s.notification FROM notification_event n \
             JOIN account a ON a.id=n.account_id LEFT JOIN account_settings s ON s.account_id=a.id AND n.event_type NOT IN (?2,?3,?4) \
             WHERE n.account_id=?1 AND n.status='pending' AND NOT EXISTS \
             (SELECT 1 FROM notification_event c WHERE c.account_id=?1 AND c.status='calling') \
             ORDER BY n.sequence LIMIT 1",
                params![account_id, CONTROL_WARNING, CONNECTION_FAILURE, EXECUTION_TIMEOUT],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, Option<String>>(2)?,
                    ))
                },
            )
            .optional()
            .map_err(database)?;
        let Some((sequence, name, settings)) = next else {
            return Ok(Value::Null);
        };
        let settings: Value = settings
            .map(|raw| serde_json::from_str(&raw))
            .transpose()
            .map_err(|error| invalid(error.to_string()))?
            .unwrap_or_else(|| json!({}));
        if !settings.is_object() {
            return Err(invalid("notification settings must be an object"));
        }
        let mut current = connection
            .query_row(
                &format!(
                    "UPDATE notification_event SET status='calling' \
                     WHERE sequence=?1 AND status='pending' RETURNING {EVENT_COLUMNS}"
                ),
                [sequence],
                event_row,
            )
            .map_err(database)?;
        let context = current["context"]
            .as_object_mut()
            .ok_or_else(|| invalid("notification context must be an object"))?;
        context
            .entry("account")
            .or_insert_with(|| json!({"id":account_id,"name":name}));
        current["code"] = json!(optional_text(&settings, "execution_notification_code")?);
        current["feishu_key"] = json!(optional_text(&settings, "feishu_key")?);
        Ok(current)
    })
}

pub(crate) fn pending_system_accounts(connection: &Connection) -> Result<Vec<i64>, AnalysisError> {
    let mut statement = connection
        .prepare(
            "SELECT DISTINCT account_id FROM notification_event
         WHERE status='pending' AND event_type IN (?1,?2,?3) ORDER BY account_id",
        )
        .map_err(database)?;
    let accounts = statement
        .query_map(
            params![CONTROL_WARNING, CONNECTION_FAILURE, EXECUTION_TIMEOUT],
            |row| row.get(0),
        )
        .map_err(database)?;
    accounts.collect::<rusqlite::Result<_>>().map_err(database)
}

fn record_account_in_connection(
    connection: &Connection,
    event: &Value,
    execution: Option<&str>,
) -> Result<Value, AnalysisError> {
    let account_id = id(event, "account_id")?;
    let finished = crate::time_us::parse(text(event, "finished_at")?).map_err(invalid)?;
    let event_type = text(event, "event_type")?;
    let ok = event["status"] == "succeeded";
    let error = optional_text(event, "error")?;
    let changed = connection.execute(
        "INSERT INTO account_notification_state(account_id,last_success_at_us,execution_id, \
         last_attempt_event_type,last_attempt_at_us,last_attempt_execution_id,last_attempt_ok,last_attempt_error) \
         SELECT id,CASE WHEN ?5 THEN ?2 END,CASE WHEN ?5 THEN ?3 END,?4,?2,?3,?5,?6 \
         FROM account WHERE id=?1 ON CONFLICT(account_id) DO UPDATE SET \
         last_success_at_us=CASE WHEN ?5 THEN ?2 ELSE last_success_at_us END, \
         execution_id=CASE WHEN ?5 THEN ?3 ELSE execution_id END, \
         last_attempt_event_type=?4,last_attempt_at_us=?2,last_attempt_execution_id=?3, \
         last_attempt_ok=?5,last_attempt_error=?6 \
         WHERE last_attempt_at_us IS NULL OR last_attempt_at_us<?2",
        params![account_id,finished,execution,event_type,ok,error],
    ).map_err(database)?;
    Ok(json!({"updated":changed==1}))
}

fn record_system_in_connection(
    connection: &Connection,
    request: &Value,
) -> Result<Value, AnalysisError> {
    let finished = crate::time_us::parse(text(request, "finished_at")?).map_err(invalid)?;
    let ok = match &request["ok"] {
        Value::Null => None,
        Value::Bool(ok) => Some(*ok),
        _ => return Err(invalid("ok must be a boolean or null")),
    };
    let account = match &request["account_id"] {
        Value::Null => None,
        _ => Some(id(request, "account_id")?),
    };
    let changed = connection.execute(
        "INSERT INTO system_notification_state(id,finished_at_us,mode,event_type,execution_id,account_id,ok,error) \
         VALUES(1,?1,?2,?3,?4,?5,?6,?7) ON CONFLICT(id) DO UPDATE SET \
         finished_at_us=excluded.finished_at_us,mode=excluded.mode,event_type=excluded.event_type, \
         execution_id=excluded.execution_id,account_id=excluded.account_id,ok=excluded.ok,error=excluded.error \
         WHERE system_notification_state.finished_at_us IS NULL OR system_notification_state.finished_at_us<excluded.finished_at_us",
        params![finished,optional_text(request,"mode")?,optional_text(request,"event_type")?,optional_text(request,"execution_id")?,account,ok,optional_text(request,"error")?],
    ).map_err(database)?;
    Ok(json!({"updated":changed==1}))
}

pub fn record_system(path: &str, request: &Value) -> Result<Value, AnalysisError> {
    let connection = open_writer(Path::new(path))?;
    immediate(&connection, || {
        record_system_in_connection(&connection, request)
    })
}

pub fn get_system(path: &str, _request: &Value) -> Result<Value, AnalysisError> {
    crate::with_read_snapshot(Path::new(path), |connection| {
        connection.query_row(
            "SELECT finished_at_us,mode,event_type,execution_id,account_id,ok,error FROM system_notification_state WHERE id=1",
            [], |row| Ok(json!({"finished_at":crate::time_us::read_optional(row, 0)?,"mode":row.get::<_,Option<String>>(1)?,"event_type":row.get::<_,Option<String>>(2)?,"execution_id":row.get::<_,Option<String>>(3)?,"account_id":row.get::<_,Option<i64>>(4)?,"ok":row.get::<_,Option<bool>>(5)?,"error":row.get::<_,Option<String>>(6)?})),
        ).optional().map_err(database).map(|row| row.unwrap_or_else(|| json!({"finished_at":null,"mode":null,"event_type":null,"execution_id":null,"account_id":null,"ok":null,"error":null})))
    })
}

/// 只终结仍在 calling 的事件；发送摘要由入口在这次提交之后独立保存。
fn finish_in_connection(
    connection: &Connection,
    request: &Value,
) -> Result<Option<Value>, AnalysisError> {
    let sequence = id(request, "sequence")?;
    let finished = crate::time_us::parse(text(request, "finished_at")?).map_err(invalid)?;
    let ok = request["ok"]
        .as_bool()
        .ok_or_else(|| invalid("ok must be a boolean"))?;
    let error = optional_text(request, "error")?;
    connection.query_row(
        "UPDATE notification_event SET status=?2,finished_at_us=?3,error=?4 WHERE sequence=?1 AND status='calling' \
         RETURNING sequence,account_id,event_type,status,finished_at_us,error",
        params![sequence,if ok {"succeeded"} else {"failed"},finished,error],
        result_row,
    ).optional().map_err(database)
}

fn result_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Value> {
    Ok(
        json!({"sequence":row.get::<_,i64>(0)?,"account_id":row.get::<_,i64>(1)?,
        "event_type":row.get::<_,String>(2)?,"status":row.get::<_,String>(3)?,
        "finished_at":crate::time_us::read_optional(row, 4)?,"error":row.get::<_,Option<String>>(5)?}),
    )
}

pub fn system_event(event: &Value) -> bool {
    matches!(
        event["event_type"].as_str(),
        Some(CONTROL_WARNING | CONNECTION_FAILURE | EXECUTION_TIMEOUT)
    )
}

fn execution_id(connection: &Connection, event: &Value) -> Result<Option<String>, AnalysisError> {
    let path = if system_event(event) {
        "$.execution_id"
    } else {
        "$.execution.id"
    };
    connection
        .query_row(
            "SELECT json_extract(context,?2) FROM notification_event WHERE sequence=?1",
            params![event["sequence"].as_i64().unwrap(), path],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()
        .map_err(database)
        .map(Option::flatten)
}

// 回执已独立提交。正常完成与重启恢复都只从被接受的事件生成摘要。
fn write_summary(
    connection: &Connection,
    event: &Value,
    mode: &Value,
) -> Result<Value, AnalysisError> {
    let execution = execution_id(connection, event)?;
    if !system_event(event) {
        return record_account_in_connection(connection, event, execution.as_deref());
    }
    let ok = match event["status"].as_str() {
        Some("succeeded") => Some(true),
        Some("failed") => Some(false),
        _ => None,
    };
    record_system_in_connection(
        connection,
        &json!({
            "account_id": event["account_id"], "event_type": event["event_type"],
            "execution_id": execution, "finished_at": event["finished_at"], "mode": mode,
            "ok": ok, "error": event["error"],
        }),
    )
}

pub fn finish(path: &str, request: &Value) -> Result<Value, AnalysisError> {
    let record_summary = match &request["record_summary"] {
        Value::Null => true,
        Value::Bool(value) => *value,
        _ => return Err(invalid("record_summary must be a boolean")),
    };
    let connection = open_writer(Path::new(path))?;
    let Some(event) = immediate(&connection, || finish_in_connection(&connection, request))? else {
        return Ok(json!({"updated":false}));
    };
    let mut result = json!({"updated":true,"status":event["status"],"finished_at":event["finished_at"],"summary_error":null});
    if record_summary {
        if let Err(error) = immediate(&connection, || {
            write_summary(&connection, &event, &request["mode"])
        }) {
            result["summary_error"] = json!(error.error);
        }
    }
    Ok(result)
}

fn pending_accounts(connection: &Connection) -> Result<Vec<i64>, AnalysisError> {
    let mut statement = connection.prepare("SELECT DISTINCT n.account_id FROM notification_event n JOIN account a ON a.id=n.account_id WHERE n.status='pending' ORDER BY n.account_id").map_err(database)?;
    let accounts = statement
        .query_map([], |row| row.get::<_, i64>(0))
        .map_err(database)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(database)?;
    Ok(accounts)
}

pub fn pending(path: &str, _: &Value) -> Result<Value, AnalysisError> {
    crate::with_read_snapshot(Path::new(path), |connection| {
        Ok(json!(pending_accounts(connection)?))
    })
}

pub fn scripts(path: &str) -> Result<Vec<String>, AnalysisError> {
    crate::with_read_snapshot(Path::new(path), |connection| {
        let mut query = connection
            .prepare(
                "SELECT DISTINCT json_extract(notification,'$.execution_notification_code') AS code
             FROM account_settings WHERE instr(code,'NOTIFICATION_REQUIRES') > 0",
            )
            .map_err(database)?;
        let rows = query.query_map([], |row| row.get(0)).map_err(database)?;
        rows.collect::<rusqlite::Result<_>>().map_err(database)
    })
}

pub fn recover(path: &str, request: &Value) -> Result<Value, AnalysisError> {
    let finished = crate::time_us::parse(text(request, "finished_at")?).map_err(invalid)?;
    let connection = open_writer(Path::new(path))?;
    let (mut unknown, accounts) = immediate(&connection, || {
        let mut statement = connection.prepare(
            "UPDATE notification_event SET status='unknown',finished_at_us=?1,error=?2 WHERE status='calling' \
             RETURNING sequence,account_id,event_type,status,finished_at_us,error",
        ).map_err(database)?;
        let rows = statement
            .query_map(params![finished, UNKNOWN], result_row)
            .map_err(database)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(database)?;
        Ok((rows, pending_accounts(&connection)?))
    })?;
    let mut summary_errors = Vec::new();
    unknown.sort_unstable_by_key(|event| event["sequence"].as_i64());
    for event in unknown {
        let result = immediate(&connection, || {
            write_summary(&connection, &event, &Value::Null)
        });
        if let Err(error) = result {
            summary_errors.push(error.error);
        }
    }
    Ok(json!({"account_ids":accounts,"summary_errors":summary_errors}))
}

pub(crate) fn execution_detail(
    connection: &Connection,
    account_id: i64,
    record_id: i64,
) -> Result<Value, AnalysisError> {
    let mut result = crate::business_detail::read_result(connection, account_id, record_id)
        .map_err(AnalysisError::from)?;
    let needs_input = !result["extra"]["server_notification_context"]
        .as_object()
        .is_some_and(|context| !context.is_empty())
        && result.get("inputs").is_none();
    let failed = result["task_status"] == "FAILED";
    let input = if needs_input || failed {
        let record =
            crate::business_detail::load(connection, "executerecord", "id", &json!(record_id))
                .map_err(AnalysisError::from)?
                .into_iter()
                .next()
                .ok_or_else(|| invalid("execution record does not exist"))?;
        // 暂存后中断时，通知沿用收尾结论，委托和成交仍取交易原始记录。
        if failed && record["display_status"] == "FAILED" {
            for field in ["status", "error", "outcome", "outcome_reason"] {
                result[field] = record[&format!("display_{field}")].clone();
            }
        }
        if !needs_input || record.get("input_id").is_none_or(Value::is_null) {
            Value::Null
        } else {
            crate::business_detail::input(connection, &record["input_id"], &record)
                .map_err(AnalysisError::from)?
        }
    } else {
        Value::Null
    };
    let mut detail = Map::new();
    detail.insert("result".into(), result);
    detail.insert("input".into(), input);
    Ok(Value::Object(detail))
}

/// 仅为声明了附加数据的执行通知打开读快照。
pub fn context_data(
    path: &str,
    account: i64,
    mut context: Value,
    daily: bool,
    history: bool,
) -> Result<Value, AnalysisError> {
    if daily {
        context["performance"] = json!({"daily_return":null});
    }
    if history {
        context["supplement_history"] = json!([]);
    }
    let Some(execution) = context["execution"]["id"]
        .as_str()
        .filter(|id| !id.is_empty())
    else {
        return Ok(context);
    };
    let assets = &context["assets"];
    let daily = daily && assets["total_assets"].is_number() && assets["update_time"].is_string();
    let groups: Vec<_> = context["execution"]["supplements"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|group| history && group["is_last"] == true)
        .cloned()
        .collect();
    if !daily && groups.is_empty() {
        return Ok(context);
    }
    let mut additions = Map::new();
    crate::with_read_snapshot(Path::new(path), |connection| {
        if daily {
            let value = notification_daily_return(connection, account, execution, assets)?;
            additions.insert("performance".into(), json!({"daily_return":value}));
        }
        if !groups.is_empty() {
            let values = supplement_history(connection, account, execution, &groups)?;
            additions.insert("supplement_history".into(), Value::Array(values));
        }
        Ok(())
    })?;
    context.as_object_mut().unwrap().extend(additions);
    Ok(context)
}

fn notification_daily_return(
    connection: &Connection,
    account: i64,
    execution: &str,
    assets: &Value,
) -> Result<Option<f64>, AnalysisError> {
    let (Some(equity), Some(observed_at)) = (
        assets["total_assets"].as_f64(),
        assets["update_time"].as_str(),
    ) else {
        return Ok(None);
    };
    let observation: Option<(i64, i64, f64)> = connection
        .query_row(
            "SELECT s.created_at_us,a.update_time_us,a.total_asset
             FROM account_asset_snapshot s JOIN business_asset_snapshot a ON a.asset_id=s.asset_fact_id
             WHERE s.account_id=?1 AND s.execution_id=?2 AND a.observation_valid IS TRUE
               AND a.total_asset IS NOT NULL AND a.update_time_us IS NOT NULL",
            params![account, execution],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(database)?;
    let Some((end, time, after)) = observation else {
        return Ok(None);
    };
    if equity != after || crate::time_us::parse(observed_at).ok() != Some(time) {
        return Ok(None);
    }
    let Some(state) = crate::analysis::state(connection, account, "all")? else {
        return Ok(None);
    };
    if state.logic_version != crate::analysis::LOGIC_VERSION
        || state.engine_version != crate::replay::ENGINE_VERSION
    {
        return Ok(None);
    }
    let day = crate::time_us::local_datetime(end).map_err(invalid)?.date();
    let previous: Option<(i64, Option<f64>)> = connection
        .query_row(
            "SELECT observed_at_us,account_equity FROM analysis_day
             WHERE account_id=?1 AND range_key='all' AND day<?2 AND observed_at_us<?3
             ORDER BY day DESC LIMIT 1",
            params![account, day.to_string(), end],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(database)?;
    let baseline = state.baseline_time.zip(state.baseline_asset);
    let basis = match (previous, baseline) {
        (Some(point), _) => Some(point),
        (None, Some((time, equity)))
            if crate::time_us::local_datetime(time)
                .map_err(invalid)?
                .date()
                < day =>
        {
            Some((time, Some(equity)))
        }
        _ => None,
    };
    let Some((start, Some(before))) = basis else {
        return Ok(None);
    };
    let mut flows = crate::cash_flows::load(connection, account)?;
    // 上次日终观测可能早于结算单记账时刻。仅把已经计入该观测的日净额移到区间左端。
    if previous.is_some() {
        let close_day = crate::time_us::local_datetime(start)
            .map_err(invalid)?
            .date()
            .to_string();
        crate::cash_flows::align_statements(&mut flows, |day| (day == close_day).then_some(start))?;
    }
    Ok(crate::cash_flows::interval(
        &flows, start, end, before, after,
    ))
}

fn supplement_history(
    connection: &Connection,
    account: i64,
    execution: &str,
    groups: &[Value],
) -> Result<Vec<Value>, AnalysisError> {
    let incomplete = || invalid("补发组汇总不完整：缺少步骤或已完成的通知快照");
    let mut statement = connection
        .prepare(
            "SELECT s.\"index\",s.status,s.execution_id,n.sequence,n.context
             FROM supplement_step s JOIN supplement_group g ON g.id=s.group_id
             LEFT JOIN notification_event n ON n.id='execution:'||s.execution_id
                 AND n.account_id=g.account_id AND n.event_type='execution.finished'
             WHERE g.account_id=?1 AND g.id=?2 ORDER BY s.\"index\"",
        )
        .map_err(database)?;
    let mut history = std::collections::BTreeMap::new();
    for group in groups {
        let last = group["effective_count"]
            .as_i64()
            .filter(|count| *count >= 0)
            .ok_or_else(incomplete)?;
        let mut rows = statement
            .query(params![account, text(group, "group_id")?])
            .map_err(database)?;
        let mut count = 0;
        while let Some(row) = rows.next().map_err(database)? {
            let index: i64 = row.get(0).map_err(database)?;
            let status: String = row.get(1).map_err(database)?;
            let execution_id: Option<String> = row.get(2).map_err(database)?;
            if index != count
                || index > last
                || (index == last
                    && (status != "finished" || execution_id.as_deref() != Some(execution)))
            {
                return Err(incomplete());
            }
            count += 1;
            if status == "cancelled" || execution_id.as_deref() == Some(execution) {
                continue;
            }
            if status != "finished" {
                return Err(incomplete());
            }
            let sequence: Option<i64> = row.get(3).map_err(database)?;
            let Some(sequence) = sequence else {
                return Err(incomplete());
            };
            if let std::collections::btree_map::Entry::Vacant(entry) = history.entry(sequence) {
                let raw: String = row.get(4).map_err(database)?;
                let context = crate::json_codec::parse(&raw).map_err(invalid)?;
                if context["execution"]["id"].as_str() != execution_id.as_deref() {
                    return Err(incomplete());
                }
                entry.insert(json!({
                    "execution": context["execution"],
                    "orders": context["orders"],
                    "trades": context["trades"],
                    "default_feishu_variables": {"trades": context["default_feishu_variables"]["trades"]},
                }));
            }
        }
        if count <= last {
            return Err(incomplete());
        }
    }
    Ok(history.into_values().collect())
}

// 行情、组合等准备阶段失败时，明细尚未写入柜台类型。日志、排重和试跑都以回执为准。
const PUBLISHED_SIMULATION: &str = "r.result_staged=0 AND e.broker_type='rebalance_signal'
    AND e.kind IN ('rebalance','clear_positions')";

fn signal_account_on(
    connection: &Connection,
    account_id: i64,
) -> Result<Option<bool>, AnalysisError> {
    connection
        .query_row(
            "SELECT broker_type=?2 FROM account WHERE id=?1",
            params![account_id, crate::accounts::SIGNAL_BROKER],
            |row| row.get(0),
        )
        .optional()
        .map_err(database)
}

fn preview_record(row: &rusqlite::Row<'_>) -> rusqlite::Result<Value> {
    Ok(json!({
        "id":row.get::<_,i64>(0)?,"execution_id":row.get::<_,Option<String>>(1)?,
        "created_at":crate::time_us::read(row, 2)?
    }))
}

pub fn preview(path: &str, request: &Value) -> Result<Value, AnalysisError> {
    let account_id = id(request, "account_id")?;
    crate::with_read_snapshot(Path::new(path), |connection| {
        let signal_account = signal_account_on(connection, account_id)? == Some(true);
        let simulation = if signal_account {
            connection.query_row(
                &format!("SELECT r.id,r.execution_id,r.created_at_us FROM executerecord r
                    JOIN execution_receipt e ON e.account_id=r.account_id AND e.execution_id=r.execution_id
                    WHERE r.account_id=?1 AND {PUBLISHED_SIMULATION} ORDER BY r.id DESC LIMIT 1"),
                [account_id], preview_record,
            ).optional().map_err(database)?
        } else {
            None
        };
        if simulation.is_none() {
            // 旧通知只作兼容回退，不能覆盖已发布的模拟调仓或清仓。
            if let Some(signal) = connection.query_row(
                "SELECT context FROM notification_event WHERE account_id=?1 AND event_type='signal.calculated' ORDER BY sequence DESC LIMIT 1",
                [account_id], |row| row.get::<_, String>(0),
            ).optional().map_err(database)? {
                let context: Value = crate::json_codec::parse(&signal).map_err(invalid)?;
                return Ok(json!({"record":null,"context":context}));
            }
        }
        let record = if signal_account {
            simulation
        } else {
            connection
                .query_row(
                    "SELECT id,execution_id,created_at_us FROM executerecord
                 WHERE account_id=?1 AND result_staged=0 ORDER BY id DESC LIMIT 1",
                    [account_id],
                    preview_record,
                )
                .optional()
                .map_err(database)?
        };
        let Some(record) = record else {
            return Ok(Value::Null);
        };
        if let Some(execution_id) = record["execution_id"]
            .as_str()
            .filter(|value| !value.is_empty())
        {
            let raw = connection
                .query_row(
                    "SELECT context FROM notification_event WHERE account_id=?1 AND id=?2",
                    params![account_id, format!("execution:{execution_id}")],
                    |row| row.get::<_, String>(0),
                )
                .optional()
                .map_err(database)?;
            if let Some(raw) = raw {
                let context: Value = crate::json_codec::parse(&raw).map_err(invalid)?;
                let object = context
                    .as_object()
                    .ok_or_else(|| invalid("notification context must be an object"))?;
                if !object.is_empty() {
                    let mut preview = json!({"record":record,"context":null});
                    preview["context"] = context;
                    return Ok(preview);
                }
            }
        }
        let detail = execution_detail(connection, account_id, record["id"].as_i64().unwrap())?;
        let account_name: String = connection
            .query_row(
                "SELECT name FROM account WHERE id=?1",
                [account_id],
                |row| row.get(0),
            )
            .map_err(database)?;
        let now = request
            .get("now")
            .map(|value| value.as_str().ok_or_else(|| invalid("now must be text")))
            .transpose()?
            .unwrap_or(record["created_at"].as_str().unwrap());
        let context = crate::notification_context::preview(
            &detail,
            &format!("{account_name}（样例）"),
            now,
            record["created_at"].as_str().unwrap(),
        )
        .map_err(|error| {
            let mut failure = AnalysisError::caused_by("NOTIFICATION_INPUT", error);
            failure.error = "最近一次执行数据不完整，无法重建通知快照".into();
            failure
        })?;
        let mut preview = json!({"record":record,"context":null});
        preview["context"] = context;
        Ok(preview)
    })
}

// 旧信号以通知序号分页。新柜台用执行记录 ID，保留低位区间给历史游标，
// 两种游标都在 JavaScript 安全整数范围内。切换柜台后不再写 signal.calculated。
const EXECUTION_CURSOR: i64 = 1 << 52;

fn simulation_records(
    connection: &Connection,
    request: &Value,
    since: Option<i64>,
    limit: usize,
) -> Result<(Vec<Value>, Value, bool), AnalysisError> {
    let account_id = id(request, "account_id")?;
    let before = request["before"].as_i64().unwrap_or(i64::MAX);
    if before <= EXECUTION_CURSOR {
        return Ok((Vec::new(), Value::Null, false));
    }
    // 在同一读快照内按页取目标、执行后资产和成交费用，不能用当前账户余额倒推。
    let owner = crate::journal::OWNER_VALID;
    let mut statement = connection.prepare(&format!(
        "WITH page AS (
          SELECT r.id, r.execution_id, r.created_at_us, r.account_id, r.input_id, r.result_input_id,
                 r.facts_complete, r.display_error, r.display_outcome_reason,
                 CASE WHEN r.task_status='TERMINATED' THEN r.task_status ELSE r.display_status END AS conclusion,
                 r.termination_reason, r.termination_cancel_unconfirmed,
                 r.termination_trigger, r.termination_mode, e.trigger_source, e.kind,
                 t.id AS target_id, t.target_mode,
                 CASE WHEN r.task_status IN ('SUCCEEDED','TERMINATED') THEN r.task_status ELSE 'FAILED' END AS receipt_status
          FROM executerecord r JOIN execution_receipt e
            ON e.account_id=r.account_id AND e.execution_id=r.execution_id
          LEFT JOIN target_weight_snapshot t ON t.execution_id=r.execution_id
            AND t.account_id=r.account_id AND t.source='execution' AND t.raw_weights_kind='mapping'
          WHERE r.account_id=?1 AND r.id<?2 AND {PUBLISHED_SIMULATION}
            AND (?3 IS NULL OR r.created_at_us>=?3) AND (?4 IS NULL OR receipt_status=?4)
            AND (?5 IS NULL OR EXISTS (SELECT 1 FROM execution_symbol_result s
                WHERE s.record_id=r.id AND instr(lower(s.map_key),lower(?5))>0
                UNION ALL SELECT 1 FROM target_weight_snapshot_weight w
                WHERE w.snapshot_id=t.id AND w.role='raw_weights' AND instr(lower(w.map_key),lower(?5))>0))
            AND (?6 IS NULL OR e.trigger_source=?6)
            -- status 保留任务回执口径，result 按列表展示的业务结论过滤，先筛选再分页。
            AND (?8 IS NULL OR coalesce(conclusion, receipt_status)=?8)
          ORDER BY r.id DESC LIMIT ?7
        ), fees AS (
          SELECT t.execution_id, CASE WHEN count(t.fee)=count(*) AND
            count(DISTINCT t.fee_currency)<=1 THEN sum(t.fee) END AS fee, max(t.fee_currency) AS currency
          FROM account_trade t JOIN page p ON t.account_id=p.account_id AND t.execution_id=p.execution_id
          WHERE t.account_id=?1 AND t.supplement IS NULL GROUP BY t.execution_id
        )
        SELECT r.execution_id,r.id,r.created_at_us,r.trigger_source,r.receipt_status,
            r.display_error,
            CASE WHEN r.receipt_status='TERMINATED' THEN r.termination_reason ELSE r.display_outcome_reason END,
            r.conclusion,c.market,
            (SELECT json_group_object(s.map_key,s.target_volume) FROM execution_symbol_result s
             WHERE s.record_id=r.id AND s.target_volume IS NOT NULL),
            CASE WHEN a.observation_valid AND {owner} THEN a.total_asset END,
            CASE WHEN a.observation_valid AND {owner} THEN a.available_cash END,
            a.currency, CASE WHEN f.execution_id IS NULL AND r.facts_complete THEN 0.0
                WHEN f.currency IS NULL OR f.currency=a.currency THEN f.fee END,
            n.status,n.error,r.termination_cancel_unconfirmed,r.termination_trigger,r.termination_mode,
            r.kind,r.target_mode,
            -- 换算或行情查询失败时仍可核对本次组合目标，不用后来的配置重算。
            CASE WHEN r.target_id IS NOT NULL THEN
              (SELECT json_group_object(w.map_key,w.value) FROM target_weight_snapshot_weight w
               WHERE w.snapshot_id=r.target_id AND w.role='raw_weights' AND w.value IS NOT NULL)
            END
        FROM page r JOIN account c ON c.id=r.account_id
        LEFT JOIN business_asset_binding b ON b.record_id=r.id AND b.path='/account_assets'
        LEFT JOIN business_asset_snapshot a ON a.asset_id=b.asset_id
        LEFT JOIN execution_input i ON i.id=a.input_id
        LEFT JOIN fees f ON f.execution_id=r.execution_id
        LEFT JOIN notification_event n ON n.account_id=r.account_id AND n.id='execution:'||r.execution_id
        ORDER BY r.id DESC"
    )).map_err(database)?;
    let args = params![
        account_id,
        before - EXECUTION_CURSOR,
        since,
        optional_text(request, "status")?,
        optional_text(request, "symbol")?,
        optional_text(request, "trigger_source")?,
        limit + 1,
        optional_text(request, "result")?
    ];
    let mut rows = statement.query(args).map_err(database)?;
    let mut records = Vec::new();
    let mut cursor = Value::Null;
    while let Some(row) = rows.next().map_err(database)? {
        if records.len() == limit {
            return Ok((records, cursor, true));
        }
        let market: String = row.get(8).map_err(database)?;
        let unit = match market.as_str() {
            "cn_stock" => "股",
            "cn_futures" => "手",
            _ => "数量",
        };
        let targets: String = row.get(9).map_err(database)?;
        let targets: Value = crate::json_codec::parse(&targets).map_err(invalid)?;
        let strategy_target = row
            .get::<_, Option<String>>(21)
            .map_err(database)?
            .map(|raw| crate::json_codec::parse(&raw).map_err(invalid))
            .transpose()?;
        cursor = json!(EXECUTION_CURSOR + row.get::<_, i64>(1).map_err(database)?);
        let execution_id: String = row.get(0).map_err(database)?;
        records.push(json!({
            "id":execution_id,"account_id":account_id,"execution_id":execution_id,
            "created_at":crate::time_us::read(row,2).map_err(database)?,
            "trigger_source":row.get::<_,String>(3).map_err(database)?,
            "status":row.get::<_,String>(4).map_err(database)?,
            "error":row.get::<_,Option<String>>(5).map_err(database)?,
            "quantity_unit":unit,"targets":targets,
            "simulation":{
                "kind":row.get::<_,String>(19).map_err(database)?,
                "target_mode":row.get::<_,Option<String>>(20).map_err(database)?,
                "strategy_target":strategy_target,
                "reason":row.get::<_,Option<String>>(6).map_err(database)?,
                "status":row.get::<_,Option<String>>(7).map_err(database)?,
                "cancel_unconfirmed":row.get::<_,Option<bool>>(16).map_err(database)?,
                "termination_trigger":row.get::<_,Option<String>>(17).map_err(database)?,
                "termination_mode":row.get::<_,Option<String>>(18).map_err(database)?,
                "equity":row.get::<_,Option<f64>>(10).map_err(database)?,
                "cash":row.get::<_,Option<f64>>(11).map_err(database)?,
                "currency":row.get::<_,Option<String>>(12).map_err(database)?,
                "fee":row.get::<_,Option<f64>>(13).map_err(database)?,
            },
            "notification_status":row.get::<_,Option<String>>(14).map_err(database)?.as_deref().unwrap_or("absent"),
            "notification_error":row.get::<_,Option<String>>(15).map_err(database)?,
        }));
    }
    Ok((records, cursor, false))
}

/// 日志页允许归档账户读取历史，不依赖当前连接或通知配置。
pub fn account_signal_records(path: &str, request: &Value) -> Result<Value, AnalysisError> {
    let account_id = request["account_id"]
        .as_i64()
        .ok_or_else(|| invalid("缺少账户 ID"))?;
    crate::with_read_snapshot(Path::new(path), |connection| {
        match signal_account_on(connection, account_id)? {
            None => Err(AnalysisError::new("ACCOUNT_NOT_FOUND", "账户不存在")),
            Some(false) => Err(AnalysisError::new("NOT_FOUND", "该账户不是调仓信号账户")),
            Some(true) => signal_records_on(connection, request),
        }
    })
}

pub fn signal_records(path: &str, request: &Value) -> Result<Value, AnalysisError> {
    crate::with_read_snapshot(Path::new(path), |connection| {
        signal_records_on(connection, request)
    })
}

fn signal_records_on(connection: &Connection, request: &Value) -> Result<Value, AnalysisError> {
    let account_id = id(request, "account_id")?;
    let limit = id(request, "limit")?.min(100) as usize;
    let before = request["before"].as_i64();
    let since = optional_text(request, "since")?
        .map(crate::time_us::parse)
        .transpose()
        .map_err(invalid)?;
    let status = optional_text(request, "status")?;
    let symbol = optional_text(request, "symbol")?;
    let trigger_source = optional_text(request, "trigger_source")?;
    let scheduled_before = optional_text(request, "scheduled_before")?;
    let followed = request["followed"].as_bool().unwrap_or(false);
    let ledger = request["ledger"].as_bool().unwrap_or(false);
    let include_daily_pnl = request["include_daily_pnl"] == true;
    let (mut records, mut cursor, more) = if request["include_simulation"] == true {
        simulation_records(connection, request, since, limit)?
    } else {
        (Vec::new(), Value::Null, false)
    };
    if more {
        return Ok(json!({"items":records, "next_cursor":cursor}));
    }
    // 普通翻页直接沿通知序号倒序取够一页。只有计划时点查询需要额外排序。
    let bound = if before.is_some() {
        "AND sequence<?2"
    } else {
        ""
    };
    let order = if scheduled_before.is_some() {
        "json_extract(context,'$.scheduled_at') DESC, sequence DESC"
    } else {
        "sequence DESC"
    };
    let mut statement = connection
        .prepare(&format!(
            "SELECT {EVENT_COLUMNS} FROM notification_event
            WHERE account_id=?1 AND event_type='signal.calculated'
            {bound} AND (?3 IS NULL OR created_at_us>=?3)
            AND (?4 IS NULL OR json_extract(context,'$.execution.status')=?4)
            AND (?11 IS NULL OR json_extract(context,'$.execution.status')=?11)
            -- 同一次调仓若同时存在旧通知与模拟回执，始终以可追溯的执行记录为准。
            AND (NOT ?12 OR NOT EXISTS (
                SELECT 1 FROM execution_receipt e JOIN executerecord r
                  ON r.execution_id=e.execution_id AND r.account_id=e.account_id
                WHERE e.account_id=?1 AND e.execution_id=json_extract(notification_event.context,'$.execution.id')
                  AND {PUBLISHED_SIMULATION}
            ))
            AND (?5 IS NULL OR EXISTS (
                SELECT 1 FROM json_each(context,'$.targets.target_volume')
                WHERE instr(lower(key),lower(?5))>0
                UNION ALL SELECT 1 FROM json_each(context,'$.node_change.changes')
                WHERE instr(lower(key),lower(?5))>0
                UNION ALL SELECT 1 FROM json_each(context,'$.adjustment.changes')
                WHERE instr(lower(key),lower(?5))>0
            ))
            AND (?7 IS NULL OR json_extract(context,'$.execution.trigger_source')=?7)
            AND (?8 IS NULL OR json_extract(context,'$.scheduled_at')<?8)
            AND (NOT ?9 OR json_extract(context,'$.followed_target')=1)
            AND (NOT ?10 OR json_type(context,'$.follow_ledger')='object')
            ORDER BY {order} LIMIT ?6"
        ))
        .map_err(database)?;
    let mut rows = statement
        .query(params![
            account_id,
            before,
            since,
            status,
            symbol,
            limit + 1,
            trigger_source,
            scheduled_before,
            followed,
            ledger,
            optional_text(request, "result")?,
            request["include_simulation"] == true,
        ])
        .map_err(database)?;
    let mut daily_pnl = None;
    let mut has_more = false;
    while let Some(row) = rows.next().map_err(database)? {
        if records.len() == limit {
            has_more = true;
            break;
        }
        let event = event_row(row).map_err(database)?;
        let context = &event["context"];
        cursor = event["sequence"].clone();
        let mut pnl = Value::Null;
        if let (true, Some(at), Some(equity)) = (
            include_daily_pnl,
            event["created_at"].as_str(),
            context["follow_ledger"]["equity"].as_f64(),
        ) {
            let calculator = match &mut daily_pnl {
                Some(calculator) => calculator,
                None => daily_pnl.insert(crate::cash_flows::SignalDailyPnl::new(
                    connection, account_id,
                )?),
            };
            pnl = calculator.evaluate(at, equity)?;
        }
        records.push(json!({
                "id": event["id"], "created_at": event["created_at"],
                "trigger_source": context["execution"]["trigger_source"],
                "status": context["execution"]["status"], "error": context["execution"]["error"],
                "account_id": account_id, "execution_id": context["execution"]["id"],
                "scheduled_at": context["scheduled_at"], "quantity_unit": context["quantity_unit"],
                "targets": context["targets"]["target_volume"],
                "node_change": context["node_change"],
                "adjustment": context["adjustment"],
                "followed_target": context["followed_target"],
                "follow_ledger": context["follow_ledger"], "daily_pnl": pnl,
                "sizing_prices": context["sizing_prices"], "settlement_prices": context["settlement_prices"],
                "notification_status": event["status"], "notification_error": event["error"],
            }));
    }
    Ok(json!({"items": records, "next_cursor": if has_more { cursor } else { Value::Null }}))
}
