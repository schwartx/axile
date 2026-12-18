//! 原生报撤事实、监测事务与读取视图。

use std::path::Path;

use chrono::{DateTime, NaiveDate, Offset, TimeZone, Utc};
use chrono_tz::Tz;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::error::AnalysisError;
use crate::storage_connection::{self, ConnectionLease};
use crate::writer_scope;

fn database(error: rusqlite::Error) -> String {
    format!("DATABASE_QUERY: {error}")
}

fn decode<T: serde::de::DeserializeOwned>(data: &str) -> Result<T, String> {
    serde_json::from_str(data).map_err(|error| format!("INVALID_DATA: {error}"))
}

fn window(start: i64, end: i64) -> Result<(), String> {
    if start >= end {
        return Err("INVALID_REQUEST: start_ms must precede end_ms".into());
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ExecutionLinks {
    account_id: i64,
    identities: Vec<(String, String)>,
}

/// 一次快照内按账户和完整订单身份查最新执行关联。
pub fn order_execution_links(path: &str, request: &Value) -> Result<Value, AnalysisError> {
    let request: ExecutionLinks = serde_json::from_value(request.clone())
        .map_err(|error| AnalysisError::new("INVALID_REQUEST", error.to_string()))?;
    if request.account_id < 1 {
        return Err(AnalysisError::new(
            "INVALID_REQUEST",
            "account_id 必须为正整数",
        ));
    }
    if request.identities.is_empty() {
        return Ok(json!([]));
    }
    let connection = storage_connection::open_reader(Path::new(path))?;
    let mut statement = connection
        .prepare(
            "WITH wanted(symbol,order_id) AS (
                SELECT json_extract(value,'$[0]'),json_extract(value,'$[1]') FROM json_each(?2)
             ), links(symbol,order_id,execution_id,observed,id) AS (
                SELECT symbol,order_id,execution_id,ts_persisted_us,id FROM execution_event
                WHERE account_id=?1 AND (symbol,order_id) IN wanted
                UNION ALL
                SELECT symbol,order_id,execution_id,occurred_at_us,id FROM order_recovery
                WHERE account_id=?1 AND (symbol,order_id) IN wanted
                UNION ALL
                SELECT r.symbol,json_extract(o.value,'$.order_id'),r.execution_id,r.occurred_at_us,r.id
                FROM order_recovery r JOIN json_each(r.details,'$.orders') o
                WHERE r.account_id=?1 AND r.kind='checkpoint' AND r.order_id IS NULL
                  AND (r.symbol,json_extract(o.value,'$.order_id')) IN wanted
                UNION ALL
                SELECT json_extract(data,'$.symbol'),json_extract(data,'$.order_id'),
                       json_extract(data,'$.execution_id'),occurred_at_us,rowid FROM order_submission
                WHERE account_id=?1 AND json_type(data,'$.execution_id')='text'
                  AND (json_extract(data,'$.symbol'),json_extract(data,'$.order_id')) IN wanted
             ), ranked AS (
                SELECT *,row_number() OVER (PARTITION BY symbol,order_id ORDER BY observed DESC,id DESC) AS rank FROM links
             ) SELECT symbol,order_id,execution_id FROM ranked WHERE rank=1 ORDER BY id DESC",
        )
        .map_err(database)?;
    let rows = statement
        .query_map(
            params![
                request.account_id,
                serde_json::to_string(&request.identities).expect("identities are serializable")
            ],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            },
        )
        .map_err(database)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(database)?;
    Ok(json!(rows))
}

pub fn summary(
    connection: &Connection,
    account_id: i64,
    start: i64,
    end: i64,
) -> Result<Value, String> {
    window(start, end)?;
    let mut result = json!({"scope":"instrumented_ctp_calls", "recorded":0,
        "sync_accepted":0,"sync_rejected":0,"unknown":0,"broker_acknowledged":0,
        "broker_rejected":0,"cancel_recorded":0,"cancel_sync_accepted":0,
        "cancel_sync_rejected":0,"cancel_unknown":0});
    let mut statement = connection
        .prepare(
            "SELECT coalesce(json_extract(data,'$.operation'),'place_order'),
         json_extract(data,'$.send_status'),json_extract(data,'$.broker_status'),count(*)
         FROM order_submission WHERE account_id=?1 AND occurred_at_us>=?2 AND occurred_at_us<?3
         GROUP BY 1,2,3",
        )
        .map_err(database)?;
    let rows = statement
        .query_map(
            params![
                account_id,
                crate::time_us::from_millis(start)?,
                crate::time_us::from_millis(end)?
            ],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, i64>(3)?,
                ))
            },
        )
        .map_err(database)?;
    for row in rows {
        let (operation, send, broker, count) = row.map_err(database)?;
        if send.as_deref() == Some("not_sent") {
            continue;
        }
        let cancel = operation == "cancel_order";
        let status = match (cancel, send.as_deref()) {
            (true, Some("accepted")) => "cancel_sync_accepted",
            (true, Some("rejected")) => "cancel_sync_rejected",
            (true, _) => "cancel_unknown",
            (false, Some("accepted")) => "sync_accepted",
            (false, Some("rejected")) => "sync_rejected",
            (false, _) => "unknown",
        };
        for key in [
            if cancel {
                "cancel_recorded"
            } else {
                "recorded"
            },
            status,
        ] {
            result[key] = json!(result[key].as_i64().unwrap() + count);
        }
        if !cancel {
            let key = match broker.as_deref() {
                Some("acknowledged") => Some("broker_acknowledged"),
                Some("rejected") => Some("broker_rejected"),
                _ => None,
            };
            if let Some(key) = key {
                result[key] = json!(result[key].as_i64().unwrap() + count);
            }
        }
    }
    Ok(result)
}

#[derive(Deserialize, Serialize)]
struct Fact {
    submission_uid: String,
    account_id: i64,
    #[serde(default = "channel")]
    channel: String,
    source: String,
    #[serde(default = "operation")]
    operation: String,
    #[serde(default)]
    execution_id: Option<String>,
    symbol: String,
    order_id: String,
    request_id: i64,
    occurred_at_ms: i64,
    #[serde(default)]
    revision: i64,
    #[serde(default = "pending")]
    send_status: String,
    #[serde(default)]
    return_code: Option<i64>,
    #[serde(default = "unknown")]
    broker_status: String,
    #[serde(default)]
    terminal: bool,
    #[serde(default)]
    error_id: Option<i64>,
}
fn channel() -> String {
    "ctp".into()
}
fn operation() -> String {
    "place_order".into()
}
fn pending() -> String {
    "pending".into()
}
fn unknown() -> String {
    "unknown".into()
}

fn validate_fact(fact: &Fact) -> Result<(), String> {
    if !["place_order", "cancel_order"].contains(&fact.operation.as_str())
        || !["pending", "accepted", "rejected", "unknown", "not_sent"]
            .contains(&fact.send_status.as_str())
        || !["unknown", "acknowledged", "rejected"].contains(&fact.broker_status.as_str())
    {
        return Err("INVALID_DATA: invalid submission status or operation".into());
    }
    Ok(())
}

pub fn page(
    connection: &Connection,
    account_id: i64,
    day: &str,
    timezone: &str,
    start: i64,
    end: i64,
    limit: i64,
) -> Result<Value, String> {
    if !crate::accounts::valid_page_limit(limit) {
        return Err("INVALID_REQUEST: limit must be 1 through 500".into());
    }
    let summary = summary(connection, account_id, start, end)?;
    let mut statement = connection.prepare(
        "SELECT data FROM order_submission WHERE account_id=?1 AND occurred_at_us>=?2 AND occurred_at_us<?3
         ORDER BY occurred_at_us DESC,submission_uid LIMIT ?4"
    ).map_err(database)?;
    let rows = statement
        .query_map(
            params![
                account_id,
                crate::time_us::from_millis(start)?,
                crate::time_us::from_millis(end)?,
                limit
            ],
            |row| row.get::<_, String>(0),
        )
        .map_err(database)?;
    let mut data = Vec::new();
    for row in rows {
        let fact: Fact = decode(&row.map_err(database)?)?;
        validate_fact(&fact)?;
        data.push(fact);
    }
    Ok(json!({"control_date":day,"timezone":timezone,"summary":summary,"data":data}))
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
struct Settings {
    order_limit: Option<i64>,
    combined_limit: Option<i64>,
    timezone: String,
    revision: i64,
    updated_at_ms: Option<i64>,
}
impl Default for Settings {
    fn default() -> Self {
        Self {
            order_limit: None,
            combined_limit: None,
            timezone: "Asia/Shanghai".into(),
            revision: 0,
            updated_at_ms: None,
        }
    }
}

fn stored_settings(connection: &Connection, account_id: i64) -> Result<Option<Settings>, String> {
    let stored: Option<String> = connection
        .query_row(
            "SELECT data FROM order_submission_monitor WHERE account_id=?1",
            [account_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(database)?;
    let config: Option<Settings> = stored.as_deref().map(decode).transpose()?;
    if let Some(config) = &config {
        validate_limits(config.order_limit, config.combined_limit)?;
    }
    Ok(config)
}

fn validate_limits(order: Option<i64>, combined: Option<i64>) -> Result<(), String> {
    if [order, combined]
        .into_iter()
        .flatten()
        .any(|value| !(1..=1_000_000_000).contains(&value))
    {
        return Err("INVALID_DATA: invalid submission monitor limit".into());
    }
    Ok(())
}

#[derive(Deserialize, Serialize)]
struct Warning {
    event_uid: String,
    account_id: i64,
    metric: String,
    value: i64,
    limit: i64,
    control_date: String,
    timezone: String,
    occurred_at_ms: i64,
    revision: i64,
    #[serde(default)]
    submission_uid: Option<String>,
    #[serde(default)]
    execution_id: Option<String>,
    source: String,
}

pub(crate) fn effective_window(now: i64, timezone: &str) -> Result<(String, i64, i64), String> {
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

fn call_limits(counts: &Value, config: &Settings) -> [(&'static str, i64, Option<i64>); 2] {
    let count = |key: &str| counts[key].as_i64().unwrap();
    let orders = count("sync_accepted") + count("sync_rejected");
    let combined = orders + count("cancel_sync_accepted") + count("cancel_sync_rejected");
    [
        ("order_calls", orders, config.order_limit),
        ("combined_calls", combined, config.combined_limit),
    ]
}

fn metric((name, value, limit): (&str, i64, Option<i64>), unknown: i64) -> Value {
    let state = match limit {
        None => "disabled",
        Some(limit) if value >= limit => "reached",
        Some(_) if unknown != 0 => "unknown",
        _ => "below",
    };
    json!({"metric":name,"value":value,"unknown":unknown,"limit":limit,"state":state})
}

pub fn monitor(
    connection: &Connection,
    account_id: i64,
    day: &str,
    timezone: &str,
    start: i64,
    end: i64,
    now: i64,
) -> Result<Value, String> {
    monitor_with_summary(connection, account_id, day, timezone, now, || {
        summary(connection, account_id, start, end)
    })
}

pub(crate) fn monitor_with_summary(
    connection: &Connection,
    account_id: i64,
    day: &str,
    timezone: &str,
    now: i64,
    same_window: impl FnOnce() -> Result<Value, String>,
) -> Result<Value, String> {
    let config = stored_settings(connection, account_id)?.unwrap_or_else(|| Settings {
        timezone: timezone.into(),
        ..Settings::default()
    });
    let (day, counts) = if config.timezone != timezone {
        let (day, start, end) = effective_window(now, &config.timezone)?;
        (day, summary(connection, account_id, start, end)?)
    } else {
        (day.to_owned(), same_window()?)
    };
    monitor_view(connection, account_id, &day, now, &config, &counts)
}

fn monitor_view(
    connection: &Connection,
    account_id: i64,
    day: &str,
    now: i64,
    config: &Settings,
    counts: &Value,
) -> Result<Value, String> {
    let unknown = counts["unknown"].as_i64().unwrap();
    let combined_unknown = unknown + counts["cancel_unknown"].as_i64().unwrap();
    let [orders, combined] = call_limits(counts, config);
    let mut statement = connection
        .prepare(
            "SELECT data FROM order_submission_warning WHERE account_id=?1
         AND json_extract(data,'$.control_date')=?2 AND json_extract(data,'$.revision')=?3",
        )
        .map_err(database)?;
    let rows = statement
        .query_map(params![account_id, day, config.revision], |row| {
            row.get::<_, String>(0)
        })
        .map_err(database)?;
    let mut warnings = Vec::<Warning>::new();
    for row in rows {
        let warning: Warning = decode(&row.map_err(database)?)?;
        if !["order_calls", "combined_calls"].contains(&warning.metric.as_str()) {
            return Err("INVALID_DATA: invalid warning metric".into());
        }
        warnings.push(warning);
    }
    warnings.sort_by(|a, b| a.metric.cmp(&b.metric));
    Ok(
        json!({"settings":config,"control_date":day,"scope":"instrumented_ctp_calls","sampled_at_ms":now,
        "metrics":[metric(orders,unknown),metric(combined,combined_unknown)],"warnings":warnings}),
    )
}

fn open_writer(path: &str) -> Result<ConnectionLease, AnalysisError> {
    if path.is_empty() || path == ":memory:" {
        return Err(AnalysisError::new(
            "DATABASE_OPEN",
            "原生报单记录需要持久化 SQLite 服务数据库",
        ));
    }
    writer_scope::open_writer(Path::new(path))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SaveFact {
    fact: Fact,
    now_ms: i64,
}

/// 同步提交事实及到值预警,返回前确保 pending 已持久化。
pub fn save_order_submission(path: &str, request: &Value) -> Result<Value, AnalysisError> {
    let request: SaveFact = serde_json::from_value(request.clone())
        .map_err(|error| AnalysisError::new("INVALID_REQUEST", error.to_string()))?;
    let fact = request.fact;
    validate_fact(&fact)?;
    if fact.account_id < 1 || fact.revision < 0 {
        return Err(AnalysisError::new(
            "INVALID_REQUEST",
            "账户身份或事实版本无效",
        ));
    }
    let connection = open_writer(path)?;
    writer_scope::immediate(&connection, || {
        let applied = connection.execute(
            "INSERT INTO order_submission(submission_uid,account_id,occurred_at_us,revision,data)
             VALUES (?1,?2,?3,?4,?5) ON CONFLICT(submission_uid) DO UPDATE SET
             occurred_at_us=excluded.occurred_at_us,revision=excluded.revision,data=excluded.data
             WHERE excluded.revision>order_submission.revision
             AND excluded.account_id=order_submission.account_id",
            params![fact.submission_uid, fact.account_id, crate::time_us::from_millis(fact.occurred_at_ms)?, fact.revision,
                serde_json::to_string(&fact).expect("fact is serializable")],
        ).map_err(database)? != 0;
        if applied {
            if let Some(config) = stored_settings(&connection, fact.account_id)? {
                record_warnings(
                    &connection,
                    fact.account_id,
                    fact.occurred_at_ms,
                    request.now_ms,
                    &config,
                    Some(&fact),
                )?;
            }
        } else {
            let account_id: i64 = connection
                .query_row(
                    "SELECT account_id FROM order_submission WHERE submission_uid=?1",
                    [&fact.submission_uid],
                    |row| row.get(0),
                )
                .map_err(database)?;
            if account_id != fact.account_id {
                return Err(AnalysisError::new(
                    "INVALID_REQUEST",
                    "报单身份不能跨账户复用",
                ));
            }
        }
        Ok(json!({"applied":applied}))
    })
}

fn record_warnings(
    connection: &Connection,
    account_id: i64,
    timestamp: i64,
    now: i64,
    config: &Settings,
    fact: Option<&Fact>,
) -> Result<(), String> {
    let (day, start, end) = effective_window(timestamp, &config.timezone)?;
    if let Some(updated) = config.updated_at_ms {
        if day < effective_window(updated, &config.timezone)?.0 {
            // 新配置不追溯到前一个自然日的迟到回报。
            return Ok(());
        }
    }
    let counts = summary(connection, account_id, start, end)?;
    write_warnings(connection, account_id, &day, now, config, fact, &counts)
}

fn write_warnings(
    connection: &Connection,
    account_id: i64,
    day: &str,
    now: i64,
    config: &Settings,
    fact: Option<&Fact>,
    counts: &Value,
) -> Result<(), String> {
    for (metric, value, limit) in call_limits(counts, config) {
        let Some(limit) = limit.filter(|limit| value >= *limit) else {
            continue;
        };
        let warning = Warning {
            event_uid: format!("{account_id}:{}:{day}:{metric}", config.revision),
            account_id,
            metric: metric.into(),
            value,
            limit,
            control_date: day.to_owned(),
            timezone: config.timezone.clone(),
            occurred_at_ms: now,
            revision: config.revision,
            submission_uid: fact.map(|fact| fact.submission_uid.clone()),
            execution_id: fact.and_then(|fact| fact.execution_id.clone()),
            source: fact
                .map_or("configuration", |fact| fact.source.as_str())
                .into(),
        };
        connection
            .execute(
                "INSERT INTO order_submission_warning(event_uid,account_id,occurred_at_us,data)
             VALUES (?1,?2,?3,?4) ON CONFLICT(event_uid) DO NOTHING",
                params![
                    warning.event_uid,
                    account_id,
                    crate::time_us::from_millis(now)?,
                    serde_json::to_string(&warning).expect("warning is serializable")
                ],
            )
            .map_err(database)?;
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SaveMonitor {
    account_id: i64,
    order_limit: Option<i64>,
    combined_limit: Option<i64>,
    timezone: String,
    now_ms: i64,
}

/// 配置版本在写锁内递增,同配置不变更,保存后立即重评估。
pub fn save_submission_monitor(path: &str, request: &Value) -> Result<Value, AnalysisError> {
    let request: SaveMonitor = serde_json::from_value(request.clone())
        .map_err(|error| AnalysisError::new("INVALID_REQUEST", error.to_string()))?;
    validate_limits(request.order_limit, request.combined_limit)?;
    if request.account_id < 1 {
        return Err(AnalysisError::new(
            "INVALID_REQUEST",
            "account_id 必须为正整数",
        ));
    }
    let (day, start, end) = effective_window(request.now_ms, &request.timezone)?;
    let connection = open_writer(path)?;
    writer_scope::immediate(&connection, || {
        let stored = stored_settings(&connection, request.account_id)?;
        let changed = stored.as_ref().map_or(true, |old| {
            (old.order_limit, old.combined_limit, &old.timezone)
                != (
                    request.order_limit,
                    request.combined_limit,
                    &request.timezone,
                )
        });
        let previous = stored.unwrap_or_else(|| Settings {
            timezone: request.timezone.clone(),
            ..Settings::default()
        });
        let current = if changed {
            Settings {
                order_limit: request.order_limit,
                combined_limit: request.combined_limit,
                timezone: request.timezone.clone(),
                revision: previous
                    .revision
                    .checked_add(1)
                    .ok_or_else(|| AnalysisError::new("INVALID_DATA", "监测版本溢出"))?,
                updated_at_ms: Some(request.now_ms),
            }
        } else {
            previous.clone()
        };
        if changed {
            connection
                .execute(
                    "INSERT INTO order_submission_monitor(account_id,data) VALUES (?1,?2)
                 ON CONFLICT(account_id) DO UPDATE SET data=excluded.data",
                    params![
                        request.account_id,
                        serde_json::to_string(&current).expect("settings are serializable")
                    ],
                )
                .map_err(database)?;
        }
        let counts = summary(&connection, request.account_id, start, end)?;
        if changed {
            write_warnings(
                &connection,
                request.account_id,
                &day,
                request.now_ms,
                &current,
                None,
                &counts,
            )?;
        }
        let view = monitor_view(
            &connection,
            request.account_id,
            &day,
            request.now_ms,
            &current,
            &counts,
        )?;
        Ok(json!({"changed":changed,"previous":previous,"current":current,"monitor":view}))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Barrier;
    use std::thread;

    fn fact(account: i64, revision: i64) -> Value {
        json!({"fact":{
            "submission_uid":"shared", "account_id":account, "source":"script",
            "symbol":"ag", "order_id":"o1", "request_id":1,
            "occurred_at_ms":1792382400000_i64, "revision":revision,
            "send_status":"accepted", "execution_id":"execution"
        }, "now_ms":1792382400001_i64})
    }

    #[test]
    fn concurrent_revisions_are_monotone_and_bound_to_the_original_account() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("orders.db");
        let path = file.to_str().unwrap();
        crate::migrations::migration_upgrade(path, &json!({"public":"head"})).unwrap();
        let db = Connection::open(path).unwrap();
        db.execute_batch(
            "INSERT INTO account(id,name,market,trade_channel,brokerage,created_at_us,updated_at_us)
             VALUES(1,'first','期货','ctp','',0,0),(2,'other','期货','ctp','',0,0);"
        ).unwrap();
        let barrier = Barrier::new(4);
        thread::scope(|scope| {
            for revision in 0..4 {
                let gate = &barrier;
                scope.spawn(move || {
                    gate.wait();
                    save_order_submission(path, &fact(1, revision)).unwrap();
                });
            }
        });
        let stale = save_order_submission(path, &fact(1, 2)).unwrap();
        assert_eq!(stale["applied"], false);
        let foreign = save_order_submission(path, &fact(2, 4)).unwrap_err();
        assert_eq!(foreign.code, "INVALID_REQUEST");
        let sql = "SELECT revision FROM order_submission WHERE account_id=1";
        let revision: i64 = db.query_row(sql, [], |row| row.get(0)).unwrap();
        assert_eq!(revision, 3);
    }
}
