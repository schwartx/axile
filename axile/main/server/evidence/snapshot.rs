//! 选择范围与数据库快照。自然日包含首尾，查询采用 UTC 半开区间。
use axile_storage::server::{collect_evidence_with_control, evidence_local_time};
use chrono::{DateTime, Datelike, Duration, NaiveDate, SecondsFormat, Utc};
use chrono_tz::Tz;
use serde_json::{json, Value};

use super::{failure, Budget, Error, Result, MAX_BYTES, MAX_EXECUTIONS, MAX_ROWS, TIMEOUT};

pub(super) struct Snapshot {
    pub data: Value,
    pub at: String,
    pub selection: Value,
    pub window: Option<(i64, i64)>,
}

pub(super) fn parse_time(value: &Value) -> Option<DateTime<Utc>> {
    DateTime::from_timestamp_micros(axile_storage::parse_time_us(value.as_str()?).ok()?)
}

fn date(value: &Value) -> Result<NaiveDate> {
    let raw = value.as_str().unwrap();
    let parsed = match raw.len() {
        10 if raw.as_bytes().get(5) == Some(&b'W') => NaiveDate::parse_from_str(raw, "%G-W%V-%u"),
        8 if raw.as_bytes().get(4) == Some(&b'W') => NaiveDate::parse_from_str(raw, "%GW%V%u"),
        8 if raw.as_bytes().get(5) == Some(&b'W') => {
            NaiveDate::parse_from_str(&format!("{raw}-1"), "%G-W%V-%u")
        }
        7 if raw.as_bytes().get(4) == Some(&b'W') => {
            NaiveDate::parse_from_str(&format!("{raw}1"), "%GW%V%u")
        }
        10 => NaiveDate::parse_from_str(raw, "%Y-%m-%d"),
        8 => NaiveDate::parse_from_str(raw, "%Y%m%d"),
        _ => return Err(Error::invalid("无效的导出日期")),
    };
    parsed
        .ok()
        .filter(|d| d.year() > 0)
        .ok_or_else(|| Error::invalid("无效的导出日期"))
}

fn timezone(name: &str) -> Result<Tz> {
    name.parse()
        .map_err(|_| failure("EVIDENCE_INVALID_TIMEZONE", "无效的 IANA 时区"))
}

fn midnight(day: NaiveDate, zone: Tz) -> DateTime<Utc> {
    let local = day.and_hms_opt(0, 0, 0).unwrap();
    evidence_local_time(local, zone).unwrap()
}

fn describe(request: &mut Value) -> Result<Value> {
    let Some(input) = request.get("window") else {
        return Ok(match request.get("execution_ids") {
            Some(ids) => json!({"basis":"explicit_execution_ids", "execution_ids":ids}),
            None => json!({"basis":"explicit_execution"}),
        });
    };
    let first = date(&input["start_date"])?;
    let last = date(&input["end_date"])?;
    if first < NaiveDate::from_ymd_opt(1, 1, 4).unwrap()
        || last > NaiveDate::from_ymd_opt(9999, 12, 28).unwrap()
    {
        return Err(failure("EVIDENCE_INVALID_RANGE", "日期超出支持范围"));
    }
    if !(0..31).contains(&(last - first).num_days()) {
        return Err(failure("EVIDENCE_INVALID_RANGE", "日期范围须为 1～31 天"));
    }
    let zone = timezone(input["timezone"].as_str().unwrap())?;
    let legacy = input["legacy_timezone"]
        .as_str()
        .filter(|name| !name.is_empty());
    if let Some(name) = legacy {
        timezone(name)?;
    }
    let start = midnight(first, zone);
    let end = midnight(last.succ_opt().unwrap(), zone);
    let selection = json!({
        "start_date":first.to_string(),"end_date":last.to_string(),
        "timezone":input["timezone"],
        "start_inclusive": start.to_rfc3339_opts(SecondsFormat::Secs, false),
        "end_exclusive": end.to_rfc3339_opts(SecondsFormat::Secs, false),
        "legacy_timezone": legacy.unwrap_or("server_local_at_export"),
        "legacy_timezone_is_assumption":true,
        "basis": "execution_activity",
    });
    request["window"] = json!({
        "start_ms":start.timestamp_millis(), "end_ms":end.timestamp_millis(),
        "coarse_start": (start-Duration::days(2)).format("%Y-%m-%dT%H:%M:%S").to_string(),
        "coarse_end": (end+Duration::days(2)).format("%Y-%m-%dT%H:%M:%S").to_string(),
        "legacy_timezone":legacy,
    });
    Ok(selection)
}

pub(super) fn collect(database: &str, mut request: Value, budget: &mut Budget) -> Result<Snapshot> {
    let selection = describe(&mut request)?;
    let window = request.get("window").map(|w| {
        (
            w["start_ms"].as_i64().unwrap(),
            w["end_ms"].as_i64().unwrap(),
        )
    });
    budget.check(0, 0)?;
    let at = super::super::now();
    request["limits"] = json!({
        "executions": MAX_EXECUTIONS, "rows": MAX_ROWS, "bytes": MAX_BYTES,
        "seconds": TIMEOUT.saturating_sub(budget.started.elapsed()).as_secs_f64(),
    });
    let data = collect_evidence_with_control(database, &request, &budget.cancelled)
        .map_err(|error| failure(&error.code, &error.error))?;
    budget.check(
        data["rows"].as_u64().unwrap(),
        data["bytes"].as_u64().unwrap(),
    )?;
    Ok(Snapshot {
        data,
        at,
        selection,
        window,
    })
}
