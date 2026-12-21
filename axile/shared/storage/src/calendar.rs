//! Assemble calendar and binding metadata from Python-written scalar facts.
//!
//! Calendar providers remain with Python's broker_type registry. Rust reads their
//! frozen per-day decisions and never calls back across the process boundary.

use chrono::{DateTime, Duration, FixedOffset, NaiveDate, NaiveDateTime};
use rusqlite::{functions::FunctionFlags, params, Connection, OptionalExtension};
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

fn read_calendar(
    connection: &Connection,
    broker_type: &str,
    first: NaiveDate,
    last: NaiveDate,
) -> Result<Value, String> {
    let first_text = first.format("%Y-%m-%d").to_string();
    let last_text = last.format("%Y-%m-%d").to_string();
    let mut statement = connection
        .prepare(
            "SELECT day,status,calendar_id,label FROM analysis_calendar_day \
             WHERE broker_type=?1 AND day>=?2 AND day<=?3 ORDER BY day",
        )
        .map_err(|error| error.to_string())?;
    let mut rows = statement
        .query(params![broker_type, first_text, last_text])
        .map_err(|error| error.to_string())?;
    let mut row = rows.next().map_err(|error| error.to_string())?;
    let mut current = first;
    let mut calendar_id = None::<String>;
    let mut label = None::<String>;
    let mut closed = Vec::new();
    let mut unavailable = Vec::new();
    let mut unavailable_count = 0;
    while current <= last {
        let day = current.format("%Y-%m-%d").to_string();
        let matches = row
            .map(|row| row.get::<_, String>(0))
            .transpose()
            .map_err(|error| error.to_string())?
            .is_some_and(|observed| observed == day);
        if matches {
            let fact = row.expect("matching calendar row");
            let status: String = fact.get(1).map_err(|error| error.to_string())?;
            for (column, previous) in [(2, &mut calendar_id), (3, &mut label)] {
                if let Some(value) = fact
                    .get::<_, Option<String>>(column)
                    .map_err(|error| error.to_string())?
                    .filter(|value| !value.is_empty())
                {
                    *previous = Some(value);
                }
            }
            match status.as_str() {
                "not_required" => return Ok(empty_calendar("not_required")),
                "unregistered" => return Ok(empty_calendar("unavailable")),
                "available_closed" => append_day(&mut closed, current),
                "unavailable" => {
                    unavailable_count += 1;
                    append_day(&mut unavailable, current);
                }
                "available_open" => {}
                _ => return Err(format!("INVALID_CALENDAR_FACT: unknown status {status:?}")),
            }
            row = rows.next().map_err(|error| error.to_string())?;
        } else {
            // A missing provider decision is unknown, never an assumed open day.
            unavailable_count += 1;
            append_day(&mut unavailable, current);
        }
        current = current
            .succ_opt()
            .ok_or("calendar date exceeds supported range")?;
    }
    let count = (last - first).num_days() + 1;
    let status = if unavailable_count == 0 {
        "available"
    } else if unavailable_count == count {
        "unavailable"
    } else {
        "partial"
    };
    Ok(
        json!({"status":status,"calendar_id":calendar_id,"label":label,
        "closed_ranges":closed,"unavailable_ranges":unavailable}),
    )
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
    let broker_type: Option<String> = connection
        .query_row(
            "SELECT broker_type FROM account WHERE id=?1",
            [account_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| error.to_string())?;
    let calendar = if let Some(broker_type) = broker_type {
        read_calendar(connection, &broker_type, start.date(), end.date())?
    } else {
        empty_calendar("unavailable")
    };
    performance["bindings"] = Value::Array(bindings);
    performance["calendar"] = calendar;
    Ok(())
}
