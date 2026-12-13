//! 账户运行态对齐的短事务与排程读取。

use std::path::Path;

use rusqlite::{params, Connection, OptionalExtension, Row};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::error::AnalysisError;
use crate::storage_connection::open_reader;
use crate::writer_scope::{immediate, open_writer};

fn database(error: rusqlite::Error) -> AnalysisError {
    AnalysisError::new("DATABASE_QUERY", error.to_string())
}

fn request<T: serde::de::DeserializeOwned>(value: &Value) -> Result<T, AnalysisError> {
    serde_json::from_value(value.clone())
        .map_err(|error| AnalysisError::new("INVALID_REQUEST", error.to_string()))
}

fn sync_row(row: &Row<'_>) -> rusqlite::Result<Value> {
    Ok(json!({
        "id": row.get::<_, i64>(0)?,
        "account_id": row.get::<_, i64>(1)?,
        "revision": row.get::<_, i64>(2)?,
        "status": row.get::<_, String>(3)?,
        "reset_worker": row.get::<_, bool>(4)?,
        "create_request_key": row.get::<_, Option<String>>(5)?,
        "attempts": row.get::<_, i64>(6)?,
        "last_error": row.get::<_, Option<String>>(7)?,
        "requested_at": crate::time_us::read(row, 8)?,
        "last_attempt_at": crate::time_us::read_optional(row, 9)?,
        "synchronized_at": crate::time_us::read_optional(row, 10)?,
    }))
}

pub(crate) fn get_on(
    connection: &Connection,
    account_id: i64,
) -> Result<Option<Value>, AnalysisError> {
    connection
        .query_row(
            "SELECT id,account_id,revision,status,reset_worker,create_request_key,attempts,
             last_error,requested_at_us,last_attempt_at_us,synchronized_at_us
             FROM accountruntimesync WHERE account_id=?1",
            [account_id],
            sync_row,
        )
        .optional()
        .map_err(database)
}

pub fn public_state(path: &str, value: &Value) -> Result<Value, AnalysisError> {
    let account_id = value["account_id"]
        .as_i64()
        .ok_or_else(|| AnalysisError::new("INVALID_REQUEST", "account_id 必须为整数"))?;
    crate::with_read_snapshot(Path::new(path), |connection| {
        let state = connection.query_row(
            "SELECT s.status,s.revision,s.attempts,s.last_error,s.last_attempt_at_us,s.synchronized_at_us FROM account a LEFT JOIN accountruntimesync s ON s.account_id=a.id WHERE a.id=?1",
            [account_id], |row| Ok(json!({"status":row.get::<_,Option<String>>(0)?,"revision":row.get::<_,Option<i64>>(1)?,"attempts":row.get::<_,Option<i64>>(2)?,"last_error":row.get::<_,Option<String>>(3)?,"last_attempt_at":crate::time_us::read_optional(row,4)?,"synchronized_at":crate::time_us::read_optional(row,5)?})),
        ).optional().map_err(database)?.ok_or_else(|| AnalysisError::new("ACCOUNT_NOT_FOUND", "账户不存在"))?;
        if state["status"].is_null() {
            return Err(AnalysisError::new(
                "ACCOUNT_SYNC_PENDING",
                "账户运行态尚待首次同步",
            ));
        }
        if !matches!(
            state["status"].as_str(),
            Some("pending" | "synchronized" | "failed")
        ) {
            return Err(AnalysisError::new("ACCOUNT_DATA", "账户运行态状态无效"));
        }
        Ok(state)
    })
}

pub(crate) fn enqueue_on(
    connection: &Connection,
    account_id: i64,
    reset_worker: bool,
    create_request_key: Option<&str>,
    now: &str,
) -> Result<Value, AnalysisError> {
    let now_us = crate::time_us::parse(now).map_err(AnalysisError::from)?;
    connection
        .query_row(
            "INSERT INTO accountruntimesync
             (account_id,revision,status,reset_worker,create_request_key,attempts,requested_at_us)
             VALUES (?1,1,'pending',?2,?3,0,?4)
             ON CONFLICT(account_id) DO UPDATE SET
             revision=revision+1,status='pending',reset_worker=reset_worker OR excluded.reset_worker,
             last_error=NULL,requested_at_us=excluded.requested_at_us,synchronized_at_us=NULL
             RETURNING id,account_id,revision,status,reset_worker,create_request_key,attempts,
             last_error,requested_at_us,last_attempt_at_us,synchronized_at_us",
            params![account_id, reset_worker, create_request_key, now_us],
            sync_row,
        )
        .map_err(database)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Begin {
    account_id: i64,
    #[serde(default)]
    scheduled: bool,
    now: String,
}

fn begin_on(connection: &Connection, input: &Begin) -> Result<Value, AnalysisError> {
    let Some(account) = crate::accounts::snapshot_on(connection, input.account_id)? else {
        return if input.scheduled {
            Ok(Value::Null)
        } else {
            Err(AnalysisError::new(
                "ACCOUNT_NOT_FOUND",
                format!("账户不存在: {}", input.account_id),
            ))
        };
    };
    if input.scheduled
        && (account["is_started"] != true
            || !matches!(account["trade_channel"].as_str(), Some("ctp" | "tq")))
    {
        return Ok(Value::Null);
    }
    let now_us = crate::time_us::parse(&input.now).map_err(AnalysisError::from)?;
    connection
        .execute(
            "INSERT INTO accountruntimesync
             (account_id,revision,status,reset_worker,attempts,requested_at_us)
             VALUES (?1,1,'pending',0,0,?2) ON CONFLICT(account_id) DO NOTHING",
            params![input.account_id, now_us],
        )
        .map_err(database)?;
    let (revision, reset_worker, portfolio_id, last_execution) = connection
        .query_row(
            "UPDATE accountruntimesync SET attempts=attempts+1,last_attempt_at_us=?2,
             status='pending',last_error=NULL,synchronized_at_us=NULL WHERE account_id=?1
             RETURNING revision,reset_worker,
             (SELECT portfolio_id FROM portfolioaccount WHERE account_id=?1 ORDER BY id DESC LIMIT 1),
             (SELECT created_at_us FROM executerecord WHERE account_id=?1 AND result_staged=0 ORDER BY id DESC LIMIT 1)",
            params![input.account_id, now_us],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, bool>(1)?,
                row.get::<_, Option<i64>>(2)?, crate::time_us::read_optional(row, 3)?)),
        )
        .map_err(database)?;
    // 开始即留审计，取消或进程退出也不会丢失已提交的尝试。
    connection
        .execute(
            "INSERT INTO accountruntimesyncattempt(account_id,revision,succeeded,error,attempted_at_us)
             VALUES (?1,?2,0,NULL,?3)",
            params![input.account_id, revision, now_us],
        )
        .map_err(database)?;
    Ok(
        json!({"account":account,"revision":revision,"reset_worker":reset_worker,
        "portfolio_id":portfolio_id,"last_execution":last_execution.unwrap_or_default(),
        "attempt_id":connection.last_insert_rowid()}),
    )
}

pub fn begin_attempt(path: &str, value: &Value) -> Result<Value, AnalysisError> {
    let input: Begin = request(value)?;
    let connection = open_writer(Path::new(path))?;
    immediate(&connection, || begin_on(&connection, &input))
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Status {
    Pending,
    Synchronized,
    Failed,
}

impl Status {
    fn as_str(&self) -> &str {
        match self {
            Self::Pending => "pending",
            Self::Synchronized => "synchronized",
            Self::Failed => "failed",
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Finish {
    account_id: i64,
    revision: i64,
    attempt_id: i64,
    status: Status,
    #[serde(default)]
    error: Option<String>,
    now: String,
}

fn finish_on(connection: &Connection, input: &Finish) -> Result<Value, AnalysisError> {
    let now_us = crate::time_us::parse(&input.now).map_err(AnalysisError::from)?;
    let succeeded = matches!(input.status, Status::Synchronized);
    let changed = connection
        .execute(
            "UPDATE accountruntimesyncattempt SET succeeded=?4,error=?5,attempted_at_us=?6
             WHERE id=?1 AND account_id=?2 AND revision=?3",
            params![
                input.attempt_id,
                input.account_id,
                input.revision,
                succeeded,
                input.error,
                now_us
            ],
        )
        .map_err(database)?;
    if changed != 1 {
        return Err(AnalysisError::new(
            "RUNTIME_ATTEMPT_NOT_FOUND",
            "运行态对齐尝试不存在",
        ));
    }
    connection
        .execute(
            "UPDATE accountruntimesync SET status=?3,last_error=?4,
             reset_worker=CASE WHEN ?5 THEN 0 ELSE reset_worker END,
             synchronized_at_us=CASE WHEN ?5 THEN ?6 ELSE synchronized_at_us END
             WHERE account_id=?1 AND revision=?2",
            params![
                input.account_id,
                input.revision,
                input.status.as_str(),
                input.error,
                succeeded,
                now_us
            ],
        )
        .map_err(database)?;
    get_on(connection, input.account_id)?.ok_or_else(|| {
        AnalysisError::new(
            "ACCOUNT_NOT_FOUND",
            format!("账户不存在: {}", input.account_id),
        )
    })
}

pub fn finish_attempt(path: &str, value: &Value) -> Result<Value, AnalysisError> {
    let input: Finish = request(value)?;
    let connection = open_writer(Path::new(path))?;
    immediate(&connection, || finish_on(&connection, &input))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Scan {
    #[serde(default)]
    started_china_only: bool,
}

pub fn scan(path: &str, value: &Value) -> Result<Value, AnalysisError> {
    let input: Scan = request(value)?;
    let connection = open_reader(Path::new(path))?;
    let mut statement = connection
        .prepare(if input.started_china_only {
            "SELECT a.id FROM account a JOIN account_settings s ON s.account_id=a.id
             WHERE a.trade_channel IN ('ctp','tq') AND json_extract(s.schedule,'$.is_started')=1 ORDER BY a.id"
        } else {
            "SELECT id FROM account ORDER BY id"
        })
        .map_err(database)?;
    let rows = statement
        .query_map([], |row| row.get::<_, i64>(0))
        .map_err(database)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(database)?;
    Ok(json!(rows))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AccountId {
    account_id: i64,
}

#[derive(Deserialize)]
struct Schedule {
    #[serde(default)]
    is_started: bool,
    #[serde(default)]
    cron_expr: String,
    #[serde(default)]
    channel_options: Value,
    #[serde(default)]
    supplement: Option<Value>,
}

pub fn scheduler_account(path: &str, value: &Value) -> Result<Value, AnalysisError> {
    let input: AccountId = request(value)?;
    let connection = open_reader(Path::new(path))?;
    let row = connection
        .query_row(
            "SELECT a.trade_channel,s.schedule,a.market,
             (SELECT portfolio_id FROM portfolioaccount WHERE account_id=a.id ORDER BY id DESC LIMIT 1)
             FROM account a JOIN account_settings s ON s.account_id=a.id WHERE a.id=?1",
            [input.account_id],
            |row| Ok((row.get::<_, String>(0)?,row.get::<_, String>(1)?,row.get::<_, String>(2)?,row.get::<_, Option<i64>>(3)?)),
        )
        .optional()
        .map_err(database)?;
    let Some((channel, schedule, market, portfolio_id)) = row else {
        return Ok(Value::Null);
    };
    let mut values = serde_json::from_str::<Value>(&schedule)
        .map_err(|error| AnalysisError::new("INVALID_DATA", error.to_string()))?;
    crate::accounts::normalize_schedule(
        values
            .as_object_mut()
            .ok_or_else(|| AnalysisError::new("INVALID_DATA", "排程配置必须是对象"))?,
    )?;
    let schedule: Schedule = serde_json::from_value(values)
        .map_err(|error| AnalysisError::new("INVALID_DATA", error.to_string()))?;
    Ok(
        json!({"trade_channel":channel,"market":market,"is_started":schedule.is_started,
        "cron_expr":schedule.cron_expr,"channel_options":schedule.channel_options,"supplement":schedule.supplement,"portfolio_id":portfolio_id}),
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Skip {
    account_id: i64,
    channel: String,
    triggered_at: String,
    calendar_id: String,
    calendar_day: String,
    calendar_label: String,
    reason_code: String,
}

pub fn record_schedule_skip(path: &str, value: &Value) -> Result<Value, AnalysisError> {
    let input: Skip = request(value)?;
    if ![
        "CALENDAR.CLOSED",
        "CALENDAR.NO_NIGHT_SESSION",
        "CALENDAR.SESSION_CLOSED",
        "CALENDAR.UNAVAILABLE",
        "BUSY",
    ]
    .contains(&input.reason_code.as_str())
    {
        return Err(AnalysisError::new("INVALID_REQUEST", "排程跳过原因无效"));
    }
    let triggered_us = crate::time_us::parse(&input.triggered_at).map_err(AnalysisError::from)?;
    let connection = open_writer(Path::new(path))?;
    immediate(&connection, || {
        connection.execute(
            "INSERT INTO schedule_skip(account_id,channel,triggered_at_us,calendar_id,calendar_day,calendar_label,reason_code)
             VALUES (?1,?2,?3,?4,?5,?6,?7)",
            params![input.account_id,input.channel,triggered_us,input.calendar_id,input.calendar_day,input.calendar_label,input.reason_code],
        ).map_err(database)?;
        Ok(json!({"id":connection.last_insert_rowid()}))
    })
}
