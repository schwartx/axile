//! 选择依据、上下文时间和计数增量的逐笔对账分别报告。

use std::collections::{HashMap, HashSet};

use axile_storage::server::{evidence_local_time, evidence_naive_time};
use chrono::{DateTime, Duration};
use chrono_tz::Tz;
use serde_json::{json, Value};

use super::{parse_time, records::array};

pub(super) fn context_time_known(item: &Value) -> bool {
    array(&item["events"])
        .iter()
        .chain([&item["intent"], &item["record"]])
        .any(|row| {
            [
                "created_at",
                "started_at",
                "finished_at",
                "ts_local_created",
            ]
            .iter()
            .any(|key| parse_time(&row[*key]).is_some())
        })
        || array(&item["controls"])
            .iter()
            .chain(array(&item["sessions"]))
            .any(|row| row["occurred_at_ms"].is_i64() || row["started_at_ms"].is_i64())
}

pub(super) fn selection_time_evidence(item: &Value) -> &'static str {
    let reasons = array(&item["selection_reasons"]);
    let has = |names: &[&str]| {
        reasons
            .iter()
            .filter_map(Value::as_str)
            .any(|s| names.contains(&s))
    };
    if has(&["explicit_execution", "explicit_execution_ids"]) {
        "explicit_id"
    } else if has(&[
        "intent_overlaps_window",
        "record_created_in_window",
        "execution_event_in_window",
        "control_event_in_window",
        "control_session_overlaps_window",
    ]) {
        "recorded_activity"
    } else if has(&["counter_bucket_context_time_assumed"]) {
        "bucket_overlap_assumed"
    } else {
        "unknown"
    }
}

type Scope<'a> = (&'a str, &'a str, &'a str, &'a str, Option<&'a str>);

fn scope<'a>(row: &'a Value, kind: &'a str, symbol: Option<&'a str>) -> Scope<'a> {
    (
        row["control_date"].as_str().unwrap_or_default(),
        row["operation"].as_str().unwrap_or_default(),
        row["source"].as_str().unwrap_or("unknown"),
        kind,
        symbol,
    )
}

// 每个 event_uid 只纳入一次，账户桶和合约桶各自对账。
fn event_times(item: &Value) -> HashMap<Scope<'_>, Vec<i64>> {
    let mut times: HashMap<_, Vec<i64>> = HashMap::new();
    let mut seen = HashSet::new();
    for row in array(&item["controls"]) {
        let (Some(id), Some(stamp)) = (row["event_uid"].as_str(), row["occurred_at_ms"].as_i64())
        else {
            continue;
        };
        if row["counted"] != true || id.is_empty() || !seen.insert(id) {
            continue;
        }
        times
            .entry(scope(row, "account", None))
            .or_default()
            .push(stamp);
        if let Some(symbol) = row["symbol"].as_str() {
            times
                .entry(scope(row, "symbol", Some(symbol)))
                .or_default()
                .push(stamp);
        }
    }
    for values in times.values_mut() {
        values.sort_unstable();
    }
    times
}

fn bucket_bounds(raw: &str, bucket: &str, zone: Option<Tz>) -> Option<(i64, i64)> {
    let span = match bucket {
        "day" => Duration::days(1),
        "minute" => Duration::minutes(1),
        _ => return None,
    };
    let raw = raw.replacen(' ', "T", 1);
    let (local, start, zone) = if let Ok(stamp) = DateTime::parse_from_rfc3339(&raw) {
        let start = stamp.timestamp_micros();
        let Some(zone) = zone else {
            return Some((start, stamp.checked_add_signed(span)?.timestamp_micros()));
        };
        (stamp.with_timezone(&zone).naive_local(), start, zone)
    } else {
        // 无时区时间须有唯一会话时区，不能从服务端当前时区臆测。
        let zone = zone?;
        let local = evidence_naive_time(&raw)?;
        (
            local,
            evidence_local_time(local, zone)?.timestamp_micros(),
            zone,
        )
    };
    // 先按本地日历加一天，夏令时切换日并非固定 24 小时。
    let end = evidence_local_time(local.checked_add_signed(span)?, zone)?.timestamp_micros();
    Some((start, end))
}

pub(super) fn counter_time_evidence(item: &Value) -> Value {
    let counters = array(&item["counters"]);
    if counters.is_empty() {
        return json!({"status":"not_recorded","basis":"persisted_control_events","unmatched_buckets":0});
    }
    let mut counts = HashMap::new();
    for row in counters {
        let kind = row["scope_type"].as_str().unwrap_or_default();
        let base = scope(row, kind, row["symbol"].as_str());
        let bucket = row["bucket_type"].as_str().unwrap_or_default();
        let start = row["bucket_start"].as_str().unwrap_or_default();
        *counts.entry((base, bucket, start)).or_insert(0_i128) +=
            i128::from(row["delta_count"].as_i64().unwrap_or_default());
    }
    let zones: HashSet<_> = array(&item["sessions"])
        .iter()
        .filter_map(|row| row["timezone"].as_str())
        .filter(|zone| !zone.is_empty())
        .collect();
    let zone = zones
        .iter()
        .next()
        .filter(|_| zones.len() == 1)
        .map(|zone| zone.parse::<Tz>())
        .transpose();
    let times = event_times(item);
    let mut unmatched = 0;
    for ((base, bucket, raw), count) in counts {
        let bounds = zone
            .as_ref()
            .ok()
            .and_then(|zone| bucket_bounds(raw, bucket, *zone));
        let Some((start, end)) = bounds.filter(|_| matches!(base.3, "account" | "symbol")) else {
            unmatched += 1;
            continue;
        };
        let stamps = times.get(&base).map(Vec::as_slice).unwrap_or_default();
        let before =
            |us: i64| stamps.partition_point(|&ms| i128::from(ms) * 1000 < i128::from(us)) as i128;
        if before(end) - before(start) != count {
            unmatched += 1;
        }
    }
    json!({"status":if unmatched == 0 {"reconciled"} else {"unknown"},
        "basis":"persisted_control_events","unmatched_buckets":unmatched})
}
