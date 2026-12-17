//! 通知 outbox 的短事务与按完成时间更新的摘要。

use std::path::Path;

use rusqlite::{params, Connection, OptionalExtension, ToSql};
use serde_json::{json, Map, Value};

use crate::error::AnalysisError;
use crate::writer_scope::{immediate, open_writer};

pub(crate) const CONTROL_WARNING: &str = "account_control.warning";
pub(crate) const CONNECTION_FAILURE: &str = "account_connection_failure";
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

fn event(
    connection: &Connection,
    column: &'static str,
    key: impl ToSql,
) -> Result<Option<Value>, AnalysisError> {
    connection
        .query_row(
            &format!("SELECT {EVENT_COLUMNS} FROM notification_event WHERE {column}=?1"),
            [key],
            event_row,
        )
        .optional()
        .map_err(database)
}

/// 在补发、intent 或控制事实调用方的事务内入队；已冻结的上下文不被覆盖。
pub(crate) fn enqueue_in_connection(
    connection: &Connection,
    request: &Value,
) -> Result<Value, AnalysisError> {
    let event_id = text(request, "id")?;
    let account_id = id(request, "account_id")?;
    let event_type = text(request, "event_type")?;
    let created_at = crate::time_us::parse(text(request, "created_at")?).map_err(invalid)?;
    if !request["context"].is_object() {
        return Err(invalid("context must be an object"));
    }
    let existing = event(connection, "id", event_id)?;
    if let Some(existing) = existing {
        if existing["account_id"] != account_id || existing["event_type"] != event_type {
            return Err(invalid(
                "notification identity conflicts with the existing event",
            ));
        }
        return Ok(existing);
    }
    connection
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
    let existing = event(connection, "id", event_id)?
        .ok_or_else(|| database(rusqlite::Error::QueryReturnedNoRows))?;
    if existing["account_id"] != account_id || existing["event_type"] != event_type {
        return Err(invalid(
            "notification identity conflicts with the existing event",
        ));
    }
    Ok(existing)
}

pub fn claim(path: &str, request: &Value) -> Result<Value, AnalysisError> {
    let account_id = id(request, "account_id")?;
    let connection = open_writer(Path::new(path))?;
    immediate(&connection, || {
        let next = connection
            .query_row(
                "SELECT n.sequence,a.name,s.notification FROM notification_event n \
             JOIN account a ON a.id=n.account_id LEFT JOIN account_settings s ON s.account_id=a.id \
             WHERE n.account_id=?1 AND n.status='pending' AND NOT EXISTS \
             (SELECT 1 FROM notification_event c WHERE c.account_id=?1 AND c.status='calling') \
             ORDER BY n.sequence LIMIT 1",
                [account_id],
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
        let mut current = event(&connection, "sequence", sequence)?
            .ok_or_else(|| invalid("notification disappeared"))?;
        let context = current["context"]
            .as_object_mut()
            .ok_or_else(|| invalid("notification context must be an object"))?;
        context
            .entry("account")
            .or_insert_with(|| json!({"id":account_id,"name":name}));
        current["code"] = json!(optional_text(&settings, "execution_notification_code")?);
        current["feishu_key"] = json!(optional_text(&settings, "feishu_key")?);
        connection.execute("UPDATE notification_event SET status='calling' WHERE sequence=?1 AND status='pending'", [sequence]).map_err(database)?;
        current["status"] = json!("calling");
        Ok(current)
    })
}

pub(crate) fn pending_system_accounts(connection: &Connection) -> Result<Vec<i64>, AnalysisError> {
    let mut statement = connection
        .prepare(
            "SELECT DISTINCT account_id FROM notification_event
         WHERE status='pending' AND event_type IN (?1,?2) ORDER BY account_id",
        )
        .map_err(database)?;
    let accounts = statement
        .query_map(params![CONTROL_WARNING, CONNECTION_FAILURE], |row| {
            row.get(0)
        })
        .map_err(database)?;
    accounts.collect::<rusqlite::Result<_>>().map_err(database)
}

pub(crate) fn record_account_in_connection(
    connection: &Connection,
    request: &Value,
) -> Result<Value, AnalysisError> {
    let account_id = id(request, "account_id")?;
    let finished = crate::time_us::parse(text(request, "finished_at")?).map_err(invalid)?;
    let event_type = text(request, "event_type")?;
    let ok = request["ok"]
        .as_bool()
        .ok_or_else(|| invalid("ok must be a boolean"))?;
    let execution = optional_text(request, "execution_id")?;
    let error = optional_text(request, "error")?;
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

pub fn record_account(path: &str, request: &Value) -> Result<Value, AnalysisError> {
    let connection = open_writer(Path::new(path))?;
    immediate(&connection, || {
        record_account_in_connection(&connection, request)
    })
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
pub(crate) fn finish_in_connection(
    connection: &Connection,
    request: &Value,
) -> Result<Value, AnalysisError> {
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
    ).optional().map_err(database).map(|row|row.unwrap_or(Value::Null))
}

fn result_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Value> {
    Ok(
        json!({"sequence":row.get::<_,i64>(0)?,"account_id":row.get::<_,i64>(1)?,
        "event_type":row.get::<_,String>(2)?,"status":row.get::<_,String>(3)?,
        "finished_at":crate::time_us::read_optional(row, 4)?,"error":row.get::<_,Option<String>>(5)?}),
    )
}

fn execution_id(connection: &Connection, event: &Value) -> Result<Option<String>, AnalysisError> {
    connection.query_row(
        "SELECT CASE WHEN event_type IN ('account_control.warning','account_connection_failure') THEN json_extract(context,'$.execution_id') \
         ELSE json_extract(context,'$.execution.id') END FROM notification_event WHERE sequence=?1",
        [event["sequence"].as_i64().unwrap()], |row|row.get::<_,Option<String>>(0),
    ).optional().map_err(database).map(Option::flatten)
}

fn account_result(event: &Value, execution_id: Option<&str>, ok: bool) -> Value {
    json!({"account_id":event["account_id"],"execution_id":execution_id,
        "event_type":event["event_type"],"finished_at":event["finished_at"],"ok":ok,"error":event["error"]})
}

pub fn finish(path: &str, request: &Value) -> Result<Value, AnalysisError> {
    let record_summary = match &request["record_summary"] {
        Value::Null => true,
        Value::Bool(value) => *value,
        _ => return Err(invalid("record_summary must be a boolean")),
    };
    let connection = open_writer(Path::new(path))?;
    let event = immediate(&connection, || finish_in_connection(&connection, request))?;
    if event.is_null() {
        return Ok(json!({"updated":false}));
    }
    let mut result = json!({"updated":true,"status":event["status"],"finished_at":event["finished_at"],"summary_error":null});
    if record_summary
        && !matches!(
            event["event_type"].as_str(),
            Some(CONTROL_WARNING | CONNECTION_FAILURE)
        )
    {
        if let Err(error) = immediate(&connection, || {
            let execution_id = execution_id(&connection, &event)?;
            record_account_in_connection(
                &connection,
                &account_result(
                    &event,
                    execution_id.as_deref(),
                    request["ok"].as_bool().unwrap(),
                ),
            )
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

pub fn recover(path: &str, request: &Value) -> Result<Value, AnalysisError> {
    let finished = crate::time_us::parse(text(request, "finished_at")?).map_err(invalid)?;
    let connection = open_writer(Path::new(path))?;
    let (unknown, accounts) = immediate(&connection, || {
        let mut statement = connection.prepare("SELECT sequence,account_id,event_type,status,finished_at_us,error FROM notification_event WHERE status='calling' ORDER BY sequence").map_err(database)?;
        let rows = statement
            .query_map([], result_row)
            .map_err(database)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(database)?;
        connection.execute("UPDATE notification_event SET status='unknown',finished_at_us=?1,error=?2 WHERE status='calling'",params![finished,UNKNOWN]).map_err(database)?;
        let accounts = pending_accounts(&connection)?;
        Ok((rows, accounts))
    })?;
    let mut summary_errors = Vec::new();
    let finished = crate::time_us::format(finished).map_err(invalid)?;
    for mut event in unknown {
        event["finished_at"] = json!(&finished);
        event["error"] = json!(UNKNOWN);
        let result = immediate(&connection, || {
            let execution_id = execution_id(&connection, &event)?;
            if matches!(
                event["event_type"].as_str(),
                Some(CONTROL_WARNING | CONNECTION_FAILURE)
            ) {
                record_system_in_connection(
                    &connection,
                    &json!({"finished_at":finished,"event_type":event["event_type"],"execution_id":execution_id,"account_id":event["account_id"],"ok":null,"error":UNKNOWN}),
                )
            } else {
                record_account_in_connection(
                    &connection,
                    &account_result(&event, execution_id.as_deref(), false),
                )
            }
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
    let result = crate::business_detail::read_result(connection, account_id, record_id)
        .map_err(AnalysisError::from)?;
    let needs_input = !result["extra"]["server_notification_context"]
        .as_object()
        .is_some_and(|context| !context.is_empty())
        && result.get("inputs").is_none();
    let mut detail = Map::new();
    detail.insert("result".into(), result);
    let input = if needs_input {
        let record =
            crate::business_detail::load(connection, "executerecord", "id", &json!(record_id))
                .map_err(AnalysisError::from)?
                .into_iter()
                .next()
                .ok_or_else(|| invalid("execution record does not exist"))?;
        if record.get("input_id").is_none_or(Value::is_null) {
            Value::Null
        } else {
            crate::business_detail::input(connection, &record["input_id"], &record)
                .map_err(AnalysisError::from)?
        }
    } else {
        Value::Null
    };
    detail.insert("input".into(), input);
    Ok(Value::Object(detail))
}

/// Read only the data requested by the server-side notification runner.
pub fn context_data(path: &str, request: &Value) -> Result<Value, AnalysisError> {
    let account = id(request, "account_id")?;
    let execution = text(request, "execution_id")?;
    crate::with_read_snapshot(Path::new(path), |connection| {
        let mut data = Map::new();
        if request["assets"].is_object() {
            let daily_return =
                notification_daily_return(connection, account, execution, &request["assets"])?;
            data.insert("performance".into(), json!({"daily_return": daily_return}));
        }
        if let Some(groups) = request["groups"]
            .as_array()
            .filter(|groups| !groups.is_empty())
        {
            let history = supplement_history(connection, account, execution, groups)?;
            data.insert("supplement_history".into(), Value::Array(history));
        }
        Ok(Value::Object(data))
    })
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
    let flows = crate::cash_flows::load(connection, account)?;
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

pub fn preview(path: &str, request: &Value) -> Result<Value, AnalysisError> {
    let account_id = id(request, "account_id")?;
    crate::with_read_snapshot(Path::new(path), |connection| {
        if let Some(signal) = connection.query_row(
            "SELECT context FROM notification_event WHERE account_id=?1 AND event_type='signal.calculated' ORDER BY sequence DESC LIMIT 1",
            [account_id], |row| row.get::<_, String>(0),
        ).optional().map_err(database)? {
            let context: Value = crate::json_codec::parse(&signal).map_err(invalid)?;
            return Ok(json!({"record":null,"context":context}));
        }
        let record = connection.query_row("SELECT id,execution_id,created_at_us FROM executerecord WHERE account_id=?1 AND result_staged=0 ORDER BY id DESC LIMIT 1",[account_id],|row| Ok(json!({"id":row.get::<_,i64>(0)?,"execution_id":row.get::<_,Option<String>>(1)?,"created_at":crate::time_us::read(row, 2)?}))).optional().map_err(database)?;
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

pub(crate) fn previous_signal_targets(
    connection: &Connection,
    account_id: i64,
) -> Result<Value, AnalysisError> {
    let previous: Option<String> = connection
        .query_row(
            "SELECT json_extract(context,'$.targets.target_volume') FROM notification_event
                 WHERE account_id=?1 AND event_type='signal.calculated'
                 AND json_extract(context,'$.execution.status')='SUCCEEDED'
                 ORDER BY sequence DESC LIMIT 1",
            [account_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(database)?;
    previous.map_or(Ok(Value::Null), |targets| {
        crate::json_codec::parse(&targets).map_err(invalid)
    })
}

pub fn signal_records(path: &str, request: &Value) -> Result<Value, AnalysisError> {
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
    crate::with_read_snapshot(Path::new(path), |connection| {
        let mut statement = connection
            .prepare(&format!(
                "SELECT {EVENT_COLUMNS} FROM notification_event
                WHERE account_id=?1 AND event_type='signal.calculated'
                AND (?2 IS NULL OR sequence<?2) AND (?3 IS NULL OR created_at_us>=?3)
                AND (?4 IS NULL OR json_extract(context,'$.execution.status')=?4)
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
                ORDER BY CASE WHEN ?8 IS NOT NULL
                    THEN json_extract(context,'$.scheduled_at') END DESC, sequence DESC LIMIT ?6"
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
            ])
            .map_err(database)?;
        let mut records = Vec::new();
        let mut daily_pnl = None;
        let mut cursor = Value::Null;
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
                "error_details": context["error_details"],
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
    })
}
