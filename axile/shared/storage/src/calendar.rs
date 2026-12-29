//! 按绩效实际覆盖区间读取绑定记录，直接从市场规则合并休市和未知日期。

use axile_accounting::market::{CalendarStatus, MarketSchedule};
use chrono::{DateTime, Duration, FixedOffset, NaiveDate, NaiveDateTime};
use rusqlite::{functions::FunctionFlags, Connection, OptionalExtension};
use serde_json::{json, Value};

/// Apply the same Shanghai-local convention as performance.local_time.
pub(crate) fn local_time(value: &str) -> Result<NaiveDateTime, String> {
    let normalized = value.replacen(' ', "T", 1);
    if let Ok(parsed) = DateTime::parse_from_rfc3339(&normalized) {
        return Ok(parsed
            .with_timezone(&FixedOffset::east_opt(8 * 60 * 60).expect("Shanghai offset"))
            .naive_local());
    }
    for pattern in ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%dT%H:%M"] {
        if let Ok(parsed) = NaiveDateTime::parse_from_str(&normalized, pattern) {
            return Ok(parsed);
        }
    }
    NaiveDate::parse_from_str(&normalized, "%Y-%m-%d")
        .ok()
        .and_then(|day| day.and_hms_opt(0, 0, 0))
        .ok_or_else(|| format!("Invalid metadata time {value:?}"))
}

pub(crate) fn canonical_time(value: &str) -> Result<String, String> {
    Ok(local_time(value)?
        .format("%Y-%m-%dT%H:%M:%S%.6f")
        .to_string())
}

pub(crate) fn timestamp_micros(value: NaiveDateTime) -> i64 {
    value.and_utc().timestamp_micros() - 28_800_000_000
}

pub(crate) fn register_time_function(connection: &Connection) -> rusqlite::Result<()> {
    connection.create_scalar_function(
        "axile_time",
        1,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |context| {
            canonical_time(&context.get::<String>(0)?).map_err(|error| {
                rusqlite::Error::UserFunctionError(Box::new(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    error,
                )))
            })
        },
    )
}

/// 交易日仅用于分组，排序、资金流和成交时间仍使用原始时刻。
pub(crate) fn performance_day(at: i64, futures: bool) -> Result<NaiveDate, String> {
    let local = crate::time_us::local_datetime(at)?;
    if futures {
        if let Some(day) = axile_accounting::calendar::trading_day(local) {
            return Ok(day);
        }
    }
    Ok(local.date())
}

pub(crate) fn futures_account(c: &Connection, id: i64) -> rusqlite::Result<bool> {
    c.query_row(
        "SELECT market='cn_futures' FROM account WHERE id=?1",
        [id],
        |r| r.get(0),
    )
}

fn empty_calendar(status: &str) -> Value {
    json!({"status":status,"calendar_id":null,"label":null,
        "closed_ranges":[],"unavailable_ranges":[]})
}

/// Merge consecutive days while holding only the last open range.
fn append_day(ranges: &mut Vec<Value>, day: NaiveDate) {
    let day_text = day.format("%Y-%m-%d").to_string();
    let previous = (day - Duration::days(1)).format("%Y-%m-%d").to_string();
    if let Some(last) = ranges.last_mut() {
        if last.get("end").and_then(Value::as_str) == Some(previous.as_str()) {
            last["end"] = Value::String(day_text);
            return;
        }
    }
    ranges.push(json!({"start":day_text,"end":day_text}));
}

fn read_calendar(schedule: MarketSchedule, first: NaiveDate, last: NaiveDate) -> Value {
    let Some((calendar_id, label)) = schedule.calendar() else {
        return empty_calendar("not_required");
    };
    let mut closed = Vec::new();
    let mut unavailable = Vec::new();
    let mut unavailable_count = 0;
    for day in first.iter_days().take_while(|day| *day <= last) {
        match schedule.calendar_day(day) {
            CalendarStatus::Closed => append_day(&mut closed, day),
            CalendarStatus::Unavailable => {
                unavailable_count += 1;
                append_day(&mut unavailable, day);
            }
            CalendarStatus::Open | CalendarStatus::NotRequired => {}
        }
    }
    let status = if unavailable_count == 0 {
        "available"
    } else if unavailable_count == (last - first).num_days() + 1 {
        "unavailable"
    } else {
        "partial"
    };
    json!({"status":status,"calendar_id":calendar_id,"label":label,
        "closed_ranges":closed,"unavailable_ranges":unavailable})
}

fn read_bindings(
    connection: &Connection,
    account_id: i64,
    start: NaiveDateTime,
    end: NaiveDateTime,
) -> Result<Vec<Value>, String> {
    // 首次观测前已经生效的绑定（含解绑）也覆盖本区间，保留真实变更时间。
    let mut statement = connection
        .prepare(
            "SELECT created_at_us,json_extract(new_value,'$') FROM account_change
             WHERE field='portfolio_id' AND account_id=?1 AND created_at_us<=?3 AND
                 (created_at_us>=?2 OR id=(
                    SELECT id FROM account_change WHERE field='portfolio_id' AND account_id=?1 AND created_at_us<=?2
                    ORDER BY created_at_us DESC,id DESC LIMIT 1))
             ORDER BY created_at_us,id",
        )
        .map_err(|error| error.to_string())?;
    let mut rows = statement
        .query([account_id, timestamp_micros(start), timestamp_micros(end)])
        .map_err(|error| error.to_string())?;
    let mut selected = Vec::new();
    while let Some(row) = rows.next().map_err(|error| error.to_string())? {
        let when: i64 = row.get(0).map_err(|error| error.to_string())?;
        let portfolio_id: Option<i64> = row.get(1).map_err(|error| error.to_string())?;
        selected.push(json!({"time": crate::time_us::format(when)?, "portfolio_id": portfolio_id}));
    }
    Ok(selected)
}

/// Complete a computed range without decoding it in Python.
pub fn enrich(
    connection: &Connection,
    account_id: i64,
    markets: &Value,
    performance: &mut Value,
) -> Result<(), String> {
    let boundaries = performance
        .get("baseline")
        .and_then(Value::as_str)
        .zip(performance.get("end").and_then(Value::as_str));
    let Some((start, end)) = boundaries else {
        performance["bindings"] = json!([]);
        performance["calendar"] = empty_calendar("unavailable");
        return Ok(());
    };
    let (start, end) = (local_time(start)?, local_time(end)?);
    let bindings = read_bindings(connection, account_id, start, end)?;
    let market: Option<String> = connection
        .query_row(
            "SELECT market FROM account WHERE id=?1",
            [account_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| error.to_string())?;
    let schedule = market
        .as_deref()
        .and_then(|id| markets[id].as_str())
        .and_then(|s| s.parse().ok());
    let calendar = match schedule {
        Some(schedule) => read_calendar(
            schedule,
            start.date(),
            performance_day(timestamp_micros(end), schedule == MarketSchedule::CnFutures)?,
        ),
        None => empty_calendar("unavailable"),
    };
    performance["bindings"] = Value::Array(bindings);
    performance["calendar"] = calendar;
    Ok(())
}
