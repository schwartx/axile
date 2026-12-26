//! 监控的持久化输入、异常会话及额度预警。

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

#[cfg(feature = "python")]
mod frames;
#[cfg(feature = "python")]
pub use frames::{QuotaFrames, QuotaMonitor, QuotaSample};

use chrono::{DateTime, Datelike, NaiveDate, SecondsFormat, Utc};
use chrono_tz::Tz;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::control_audit::{event, EVENT_COLUMNS};
use crate::error::AnalysisError;

use crate::notifications::{pending_system_accounts, CONTROL_WARNING};
#[cfg(feature = "runtime")]
use axile_accounting::control::{ControlSession, QueueRow, Quota, Rules, Window};

/// 实时和历史采样使用相同的窗口、合约模板和共享组口径。
#[cfg(feature = "runtime")]
pub fn quota_rules(
    quota: &Quota,
    session: &ControlSession,
    w: &Window,
    waiting: &[QueueRow],
) -> Vec<crate::quota::Rule> {
    let (mut ops, mut symbols) = quota.names(w);
    ops.extend(session.operations.keys().map(String::as_str));
    ops.extend(["place_order", "cancel_order"]);
    symbols.extend(waiting.iter().filter_map(|(q, _)| q.3.as_deref()));
    let mut result = Vec::new();
    let mut append =
        |scope: &str, op: &str, members: &[String], symbol: Option<&str>, rules: Rules| {
            let template = scope == "symbol" && symbol.is_none();
            let label = if template {
                Some("每个合约")
            } else {
                symbol
            };
            for (i, key) in ["per_day", "per_minute", "min_interval_ms"]
                .into_iter()
                .enumerate()
            {
                let rule = rules[i];
                if i == 2 && rule.is_none() {
                    continue;
                }
                let limit = rule.map(|r| r.0);
                let value = if template {
                    None
                } else if i == 2 {
                    quota.last(members, symbol).map(|t| (w.3 - t).max(0))
                } else {
                    let (kind, start) = if i == 0 {
                        ("day", &w.1)
                    } else {
                        ("minute", &w.2)
                    };
                    Some(quota.count(members, symbol, &w.0, kind, start))
                };
                let diff = limit.zip(value).map(|(l, v)| (l - v).max(0));
                result.push(crate::quota::Rule {
                    id: format!("{}:{op}:{key}", label.unwrap_or(scope)),
                    operation: op.into(),
                    scope: scope.into(),
                    symbol: label.map(str::to_owned),
                    rule: key.into(),
                    value,
                    limit,
                    remaining: if i == 2 { None } else { diff },
                    estimated_wait_ms: if i == 2 { diff.unwrap_or(0) } else { 0 },
                    on_trigger: rule.map(|(_, block)| if block { "block" } else { "wait" }.into()),
                });
            }
        };
    for op in ops {
        let policy = session.operations.get(op);
        let members = [op.to_owned()];
        append(
            "account",
            op,
            &members,
            None,
            policy.map_or([None; 3], |p| p.1),
        );
        if let Some(local) = policy.and_then(|p| p.2) {
            if symbols.is_empty() {
                append("symbol", op, &members, None, local);
            }
            for &symbol in &symbols {
                append("symbol", op, &members, Some(symbol), local);
            }
        }
    }
    for (group, (limits, members)) in &session.groups {
        append("group", group, members, None, *limits);
    }
    result
}

fn database(error: rusqlite::Error) -> AnalysisError {
    AnalysisError::new("CONTROL_MONITOR", error.to_string())
}

fn invalid(message: impl Into<String>) -> AnalysisError {
    AnalysisError::new("INVALID_REQUEST", message)
}

fn integer(value: &Value, key: &str) -> Result<i64, AnalysisError> {
    value[key]
        .as_i64()
        .ok_or_else(|| invalid(format!("{key} 必须是整数")))
}

fn text<'a>(value: &'a Value, key: &str) -> Result<&'a str, AnalysisError> {
    value[key]
        .as_str()
        .ok_or_else(|| invalid(format!("{key} 必须是字符串")))
}

const SESSION_COLUMNS: &str = "id,instance_id,account_id,execution_id,context_kind,source,timezone,started_at_us,finished_at_us,status";

fn session(row: &rusqlite::Row<'_>) -> rusqlite::Result<Value> {
    let execution_id: String = row.get(3)?;
    let kind: String = row.get(4)?;
    Ok(json!({
        "id":row.get::<_,i64>(0)?,"instance_id":row.get::<_,String>(1)?,
        "account_id":row.get::<_,i64>(2)?,"execution_id":execution_id,
        "context_kind":kind,"source":row.get::<_,String>(5)?,
        "effective_context_kind":crate::control_audit::context_kind(&kind,&execution_id),
        "timezone":row.get::<_,String>(6)?,"started_at_ms":row.get::<_,i64>(7)?.div_euclid(1_000),
        "finished_at_ms":row.get::<_,Option<i64>>(8)?.map(|value| value.div_euclid(1_000)),"status":row.get::<_,String>(9)?
    }))
}

/// 内存会话只补充尚未落库的身份，提交回执尚在途时以 SQLite 为准。
fn merge_live_sessions(
    connection: &Connection,
    mut rows: Vec<Value>,
    live: &Value,
) -> Result<Vec<Value>, AnalysisError> {
    let mut persisted = connection
        .prepare_cached("SELECT EXISTS(SELECT 1 FROM account_control_session WHERE instance_id=?1)")
        .map_err(database)?;
    for row in live.as_array().into_iter().flatten() {
        if persisted
            .query_row([text(row, "instance_id")?], |r| r.get::<_, bool>(0))
            .map_err(database)?
        {
            continue;
        }
        let mut row = row.clone();
        row["effective_context_kind"] = json!(crate::control_audit::context_kind(
            text(&row, "context_kind")?,
            text(&row, "execution_id")?
        ));
        rows.push(row);
    }
    rows.sort_by_key(|row| {
        (
            row["started_at_ms"].as_i64(),
            row["id"].is_null(),
            row["id"].as_i64(),
        )
    });
    Ok(rows)
}

fn sessions_on(connection: &Connection, request: &Value) -> Result<Vec<Value>, AnalysisError> {
    let account_id = integer(request, "account_id")?;
    let day = NaiveDate::parse_from_str(text(request, "control_date")?, "%Y-%m-%d")
        .map_err(|error| invalid(error.to_string()))?
        .and_hms_opt(0, 0, 0)
        .expect("midnight")
        .and_utc()
        .timestamp_micros();
    // 先覆盖所有合法 UTC 偏移，再按会话时区精筛缺口。
    let lower = day - 86_400_000_000;
    let upper = day + 172_800_000_000;
    let mut selected = latest_sessions(connection, account_id)?;
    let mut statement = connection
        .prepare(&format!(
            "SELECT {SESSION_COLUMNS} FROM account_control_session
         WHERE account_id=?1 AND status='active'
         UNION ALL SELECT {SESSION_COLUMNS} FROM account_control_session
         WHERE account_id=?1 AND status='incomplete'
           AND finished_at_us>=?2 AND started_at_us<?3
         UNION ALL SELECT {SESSION_COLUMNS} FROM account_control_session
         WHERE account_id=?1 AND status='incomplete'
           AND finished_at_us IS NULL AND started_at_us<?3"
        ))
        .map_err(database)?;
    let mut rows = statement
        .query(params![account_id, lower, upper])
        .map_err(database)?;
    while let Some(row) = rows.next().map_err(database)? {
        selected.insert(
            row.get::<_, i64>(0).map_err(database)?,
            session(row).map_err(database)?,
        );
    }
    merge_live_sessions(
        connection,
        selected.into_values().collect(),
        &request["live_sessions"],
    )
}

// 最新会话用于发现新提交，最新执行用于关联采样。其它已关闭会话的计数由基线查询提供。
fn latest_sessions(
    connection: &Connection,
    account_id: i64,
) -> Result<BTreeMap<i64, Value>, AnalysisError> {
    let mut selected = BTreeMap::new();
    // shortcut: 按旧分类倒序找最新执行，账户操作尾部过长时再增加规范分类索引。
    let mut statement = connection
        .prepare(&format!(
        "SELECT {SESSION_COLUMNS} FROM account_control_session WHERE account_id=?1 ORDER BY id DESC"
    ))
        .map_err(database)?;
    let mut rows = statement.query([account_id]).map_err(database)?;
    let mut newest = true;
    while let Some(row) = rows.next().map_err(database)? {
        let execution: String = row.get(3).map_err(database)?;
        let kind: String = row.get(4).map_err(database)?;
        let execution =
            crate::control_audit::context_kind(&kind, &execution) != "account_operation";
        if newest || execution {
            selected.insert(
                row.get::<_, i64>(0).map_err(database)?,
                session(row).map_err(database)?,
            );
        }
        if execution {
            break;
        }
        newest = false;
    }
    Ok(selected)
}

pub fn control_monitor_inputs(path: &str, request: &Value) -> Result<Value, AnalysisError> {
    let connection = crate::storage_connection::open_reader(Path::new(path))?;
    connection
        .execute_batch("BEGIN DEFERRED")
        .map_err(database)?;
    let mut statement = connection
        .prepare(
            "SELECT a.id,a.broker_type,
            coalesce(json_extract(s.execution,'$.account_control_preset'),'default'),
            json_extract(s.execution,'$.account_control_override')
         FROM account a LEFT JOIN account_settings s ON s.account_id=a.id ORDER BY a.id",
        )
        .map_err(database)?;
    let mut rows = statement.query([]).map_err(database)?;
    let mut accounts = Vec::new();
    while let Some(row) = rows.next().map_err(database)? {
        let raw: Option<String> = row.get(3).map_err(database)?;
        let override_value: Value = raw
            .map(|raw| serde_json::from_str(&raw))
            .transpose()
            .map_err(|error| AnalysisError::new("INVALID_DATA", error.to_string()))?
            .unwrap_or(Value::Null);
        let id = row.get::<_, i64>(0).map_err(database)?;
        let live = &request[id.to_string()];
        let latest = merge_live_sessions(
            &connection,
            latest_sessions(&connection, id)?.into_values().collect(),
            live,
        )?;
        accounts.push(json!({
            "id":id,"sessions":latest,"live_sessions":live,
            "broker_type":row.get::<_,String>(1).map_err(database)?,
            "account_control_preset":row.get::<_,String>(2).map_err(database)?,
            "account_control_override":override_value
        }));
    }
    Ok(json!({"accounts":accounts}))
}

pub fn control_monitor_recover(path: &str, request: &Value) -> Result<Value, AnalysisError> {
    let now = crate::time_us::from_millis(integer(request, "now_ms")?).map_err(invalid)?;
    let account_id = request["account_id"].as_i64();
    let active: bool = crate::storage_connection::open_reader(Path::new(path))?.query_row(
        "SELECT EXISTS(SELECT 1 FROM account_control_session WHERE status='active' AND (?1 IS NULL OR account_id=?1))",
        [account_id], |row| row.get(0),
    ).map_err(database)?;
    if !active {
        return Ok(json!({"updated":0}));
    }
    let connection = crate::writer_scope::open_writer(Path::new(path))?;
    crate::writer_scope::immediate(&connection, || {
        let updated = connection.execute(
            "UPDATE account_control_session SET status='incomplete',finished_at_us=?1 WHERE status='active' AND (?2 IS NULL OR account_id=?2)",
            params![now,request["account_id"].as_i64()],
        ).map_err(database)?;
        Ok(json!({"updated":updated}))
    })
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct QuotaWarning {
    account_id: i64,
    execution_id: String,
    operation: String,
    control_date: String,
    timezone: String,
    occurred_at_ms: i64,
    used: i64,
    limit: i64,
    warning_percent: i64,
    threshold_count: i64,
    remaining: i64,
    #[serde(default = "warning_source")]
    source: String,
}

fn warning_source() -> String {
    "axile_local_allowed".to_owned()
}

impl QuotaWarning {
    fn context(&self, name: &str) -> Result<Value, AnalysisError> {
        if !matches!(self.operation.as_str(), "place_order" | "cancel_order")
            || self.used < 0
            || self.limit <= 0
            || !(1..=99).contains(&self.warning_percent)
            || self.threshold_count <= 0
            || self.remaining < 0
            || self.source != "axile_local_allowed"
        {
            return Err(invalid("无效额度预警"));
        }
        let timezone: Tz = self.timezone.parse().map_err(|_| invalid("无效预警时区"))?;
        let at = DateTime::<Utc>::from_timestamp_millis(self.occurred_at_ms)
            .ok_or_else(|| invalid("无效预警发生时间"))?
            .with_timezone(&timezone);
        if !(1..=9999).contains(&at.year()) {
            return Err(invalid("无效预警发生时间"));
        }
        let precision = if at.timestamp_subsec_micros() == 0 {
            SecondsFormat::Secs
        } else {
            SecondsFormat::Micros
        };
        let mut quota = serde_json::to_value(self).map_err(|error| invalid(error.to_string()))?;
        let quota = quota.as_object_mut().unwrap();
        for key in ["account_id", "execution_id", "occurred_at_ms"] {
            quota.remove(key);
        }
        Ok(json!({
            "event_id":self.event_id(),"event_type":CONTROL_WARNING,"execution_id":self.execution_id,
            "occurred_at":at.to_rfc3339_opts(precision,false),
            "account":{"id":self.account_id,"name":name},"error":null,"quota":quota,"is_test":false
        }))
    }

    fn event_id(&self) -> String {
        warning_id(
            self.account_id,
            &self.timezone,
            &self.control_date,
            &self.operation,
        )
    }
}

fn warning_id(account: i64, timezone: &str, date: &str, operation: &str) -> String {
    format!("account-control.warning:{account}:{timezone}:{date}:{operation}")
}

pub(crate) fn enqueue_quota_warnings_on(
    connection: &Connection,
    warnings: &Value,
    created_at: &str,
) -> Result<Value, AnalysisError> {
    let warnings: Vec<QuotaWarning> =
        serde_json::from_value(warnings.clone()).map_err(|error| invalid(error.to_string()))?;
    let contexts = warnings
        .iter()
        .map(|warning| warning.context(""))
        .collect::<Result<Vec<_>, _>>()?;
    let created_at = crate::time_us::parse(created_at).map_err(invalid)?;
    let mut queued = BTreeSet::new();
    for (warning, mut context) in warnings.iter().zip(contexts) {
        let name: Option<String> = connection
            .query_row(
                "SELECT name FROM account WHERE id=?1",
                [warning.account_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(database)?;
        let Some(name) = name else { continue };
        context["account"]["name"] = json!(name);
        let inserted = connection
            .execute(
                "INSERT INTO notification_event(id,account_id,created_at_us,event_type,context,status)
             VALUES (?1,?2,?3,?4,?5,'pending') ON CONFLICT(id) DO NOTHING",
                params![
                    warning.event_id(),
                    warning.account_id,
                    created_at,
                    CONTROL_WARNING,
                    context.to_string()
                ],
            )
            .map_err(database)?;
        if inserted != 0 {
            queued.insert(warning.account_id);
        }
    }
    Ok(json!({"queued_accounts":queued}))
}

fn history_on(connection: &Connection, request: &Value) -> Result<Value, AnalysisError> {
    let mut history = json!(crate::control_store::load_baseline_on(connection, request)?);
    let mut statement = connection
        .prepare(&format!(
            "SELECT {EVENT_COLUMNS} FROM account_control_event WHERE account_id=?1 ORDER BY occurred_at_us DESC,id DESC LIMIT 100"
        ))
        .map_err(database)?;
    let mut rows = statement
        .query([integer(request, "account_id")?])
        .map_err(database)?;
    let mut records = Vec::new();
    while let Some(row) = rows.next().map_err(database)? {
        let mut value = event(row)?;
        value.as_object_mut().unwrap().retain(|key, _| {
            matches!(
                key.as_str(),
                "event_uid"
                    | "occurred_at_ms"
                    | "operation"
                    | "symbol"
                    | "decision"
                    | "outcome"
                    | "metadata"
            )
        });
        records.push(value);
    }
    history["records"] = json!(records);
    Ok(history)
}

fn refresh_on(connection: &Connection, requests: &[Value]) -> Result<Value, AnalysisError> {
    let mut data = Vec::new();
    let mut warnings = Vec::new();
    let mut accepted_warning_sources = Vec::new();
    let mut warning_error: Option<&str> = None;
    for request in requests {
        let account_id = integer(request, "account_id")?;
        let now = integer(request, "now_ms")?;
        if let Some(instance_id) = request["mark_incomplete"].as_str() {
            connection
                .execute(
                    "UPDATE account_control_session SET status='incomplete',finished_at_us=?1
                 WHERE account_id=?2 AND instance_id=?3 AND status='active'",
                    params![
                        crate::time_us::from_millis(now).map_err(invalid)?,
                        account_id,
                        instance_id
                    ],
                )
                .map_err(database)?;
        }
        let sessions = sessions_on(connection, request)?;
        let signature: Vec<Value> = sessions
            .iter()
            .map(|session| json!([session["instance_id"], session["status"]]))
            .collect();
        let history =
            if request["read_history"] == true || request["history_sessions"] != json!(signature) {
                history_on(connection, request)?
            } else {
                Value::Null
            };
        let incomplete = if history.is_null() {
            crate::control_store::incomplete_history_on(connection, request)?
        } else {
            history["incomplete"].as_bool().unwrap()
        };
        let mut state = json!({
            "account_id":account_id,"sessions":sessions,"history":history,"incomplete":incomplete
        });
        state["call_limits"] = call_limits(connection, account_id)?;
        for source in request["warning_sources"].as_array().into_iter().flatten() {
            let Some(instance) = source["instance_id"].as_str() else {
                continue;
            };
            let known: bool = connection.query_row(
                "SELECT EXISTS(SELECT 1 FROM account_control_session WHERE instance_id=?1 AND account_id=?2)",
                params![instance, account_id], |row| row.get(0),
            ).map_err(database)?;
            if !known
                && !request["live_sessions"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|row| row["instance_id"] == instance)
            {
                continue;
            }
            accepted_warning_sources.push(json!([account_id, instance]));
            for warning in source["warnings"].as_array().into_iter().flatten() {
                if warning["account_id"].as_i64() != Some(account_id) {
                    warning_error = Some("额度预警与账户不匹配");
                }
                warnings.push(warning.clone());
            }
        }
        data.push(state);
    }
    Ok(json!({"data":data,"warnings":warnings,
            "accepted_warning_sources":accepted_warning_sources,"warning_error":warning_error}))
}

pub fn control_monitor_refresh(path: &str, request: &Value) -> Result<Value, AnalysisError> {
    let requests = request["accounts"]
        .as_array()
        .ok_or_else(|| invalid("accounts 必须是数组"))?;
    let created_at = text(request, "created_at")?;
    let has_updates = requests
        .iter()
        .any(|row| row["mark_incomplete"].is_string());
    let has_warnings = requests.iter().any(|request| {
        request["warning_sources"]
            .as_array()
            .is_some_and(|rows| !rows.is_empty())
    });
    let connection = if has_updates || has_warnings {
        crate::writer_scope::open_writer(Path::new(path))?
    } else {
        crate::storage_connection::open_reader(Path::new(path))?
    };
    let mut result = if has_updates {
        crate::writer_scope::immediate(&connection, || refresh_on(&connection, requests))?
    } else {
        connection
            .execute_batch("BEGIN DEFERRED")
            .map_err(database)?;
        let result = refresh_on(&connection, requests)?;
        connection.execute_batch("COMMIT").map_err(database)?;
        result
    };
    let warnings = result.as_object_mut().unwrap().remove("warnings").unwrap();
    result["warnings_committed"] = json!(result["warning_error"].is_null());
    if result["warnings_committed"] == true && !warnings.as_array().unwrap().is_empty() {
        if let Err(error) = crate::writer_scope::immediate(&connection, || {
            enqueue_quota_warnings_on(&connection, &warnings, created_at)
        }) {
            result["warnings_committed"] = json!(false);
            result["warning_error"] = json!(error.to_string());
        }
    }
    result["pending_accounts"] = json!(pending_system_accounts(&connection)?);
    Ok(result)
}

pub fn effective_window(now: i64, timezone: &str) -> Result<(String, i64, i64), String> {
    use chrono::{Offset, TimeZone};
    let tz: Tz = timezone
        .parse()
        .map_err(|_| "INVALID_DATA: invalid monitor timezone".to_owned())?;
    let date = DateTime::<Utc>::from_timestamp_millis(now)
        .ok_or("INVALID_REQUEST: invalid now_ms")?
        .with_timezone(&tz)
        .date_naive();
    let midnight = |date: NaiveDate| -> Result<i64, String> {
        let local = date.and_hms_opt(0, 0, 0).unwrap();
        if let Some(value) = tz.from_local_datetime(&local).earliest() {
            return Ok(value.timestamp_millis());
        }
        // Python ZoneInfo attaches the pre-transition offset to nonexistent midnight.
        let prior = local - chrono::Duration::hours(12);
        let offset = tz
            .offset_from_local_datetime(&prior)
            .earliest()
            .ok_or("INVALID_DATA: cannot resolve monitor midnight")?
            .fix()
            .local_minus_utc();
        Ok(local.and_utc().timestamp_millis() - i64::from(offset) * 1000)
    };
    Ok((
        date.to_string(),
        midnight(date)?,
        midnight(date.succ_opt().ok_or("INVALID_REQUEST: day overflow")?)?,
    ))
}

// 沿用原有阈值配置，历史报单流水和告警表不再写入。
fn call_limits(connection: &Connection, account: i64) -> Result<Value, AnalysisError> {
    let data: Option<String> = connection
        .query_row(
            "SELECT data FROM order_submission_monitor WHERE account_id=?1",
            [account],
            |row| row.get(0),
        )
        .optional()
        .map_err(database)?;
    let limits: Value = serde_json::from_str(data.as_deref().unwrap_or("{}"))
        .map_err(|e| invalid(e.to_string()))?;
    Ok(
        json!({"order_limit":limits["order_limit"],"cancel_limit":limits["cancel_limit"],"combined_limit":limits["combined_limit"]}),
    )
}

pub fn save_call_limits(path: &str, request: &Value) -> Result<Value, AnalysisError> {
    let account = integer(request, "account_id")?;
    let limits = &request["limits"];
    let connection = crate::writer_scope::open_writer(Path::new(path))?;
    crate::writer_scope::immediate(&connection, || {
        connection.execute("INSERT INTO order_submission_monitor(account_id,data) VALUES (?1,?2) ON CONFLICT(account_id) DO UPDATE SET data=excluded.data",params![account,limits.to_string()]).map_err(database)?;
        call_limits(&connection, account)
    })
}
