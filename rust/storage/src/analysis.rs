//! Backend analysis: typed current state and daily outputs, without frozen fact copies.
pub(crate) mod contribution;
pub(crate) mod external;
mod history;
pub(crate) mod income;
mod inputs;
pub(crate) mod manual_quotes;
mod multipliers;
mod read;
pub(crate) mod settlement;
pub(crate) mod window;
use crate::error::AnalysisError;
pub(crate) use read::{chart, costs, detail, status, summaries};
use rusqlite::{params, types::Value as SqlValue, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::Path;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use std::time::{Duration, Instant};
pub(crate) const LOGIC_VERSION: &str = "46";
pub(crate) const TABLES: [&str; 5] = [
    "analysis_state",
    "analysis_replay_position",
    "analysis_contribution_state",
    "analysis_day",
    "analysis_contribution_day",
];
pub(crate) fn sql(e: rusqlite::Error) -> AnalysisError {
    AnalysisError::caused_by("ANALYSIS_DATABASE", e)
}
pub(crate) fn failure(code: &str, message: impl Into<String>) -> AnalysisError {
    AnalysisError::new(code, message)
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(crate) struct State {
    pub account_id: i64,
    pub range_key: String,
    pub version: i64,
    pub logic_version: String,
    pub engine_version: String,
    #[serde(rename = "computed_at_us")]
    pub computed_at: i64,
    pub fee_rate: f64,
    pub trade_channel: String,
    pub max_id: i64,
    #[serde(rename = "start_us")]
    pub start: i64,
    #[serde(rename = "last_time_us")]
    pub last_time: Option<i64>,
    pub last_id: Option<i64>,
    pub initial_equity: Option<f64>,
    #[serde(rename = "baseline_time_us")]
    pub baseline_time: Option<i64>,
    pub baseline_id: Option<i64>,
    pub baseline_execution: Option<String>,
    pub baseline_asset: Option<f64>,
    pub observations: i64,
    pub invalid_assets: i64,
    pub used: i64,
    pub target_used: i64,
    pub skipped: i64,
    pub missing_target: i64,
    pub missing_price: i64,
    #[serde(rename = "skip_first_us")]
    pub skip_first: Option<i64>,
    #[serde(rename = "skip_last_us")]
    pub skip_last: Option<i64>,
    pub target_skipped: i64,
    pub target_missing_target: i64,
    pub target_missing_price: i64,
    #[serde(rename = "target_skip_first_us")]
    pub target_skip_first: Option<i64>,
    #[serde(rename = "target_skip_last_us")]
    pub target_skip_last: Option<i64>,
    pub fallback_count: i64,
    #[serde(rename = "executable_start_us")]
    pub executable_start: Option<i64>,
    #[serde(rename = "target_start_us")]
    pub target_start: Option<i64>,
    pub executable_equity: Option<f64>,
    pub target_equity: Option<f64>,
    pub executable_initialized: i64,
    pub target_initialized: i64,
    pub executable_previous_close: Option<f64>,
    pub target_previous_close: Option<f64>,
    pub executable_close_day: Option<String>,
    pub target_close_day: Option<String>,
    pub executable_close_equity: Option<f64>,
    pub target_close_equity: Option<f64>,
    pub current_day: Option<String>,
    pub last_asset: Option<f64>,
    pub last_execution: Option<String>,
    pub day_participant: i64,
    #[serde(rename = "contribution_time_us")]
    pub contribution_time: Option<i64>,
    pub contribution_day: Option<String>,
    pub contribution_currency: Option<String>,
    pub initial_known: i64,
    #[serde(skip)]
    pub anchor: Option<[Option<f64>; 2]>,
}

/// Bind named typed columns. JSON only crosses the Rust value boundary; no JSON body is stored.
pub(crate) fn put(c: &Connection, table: &str, value: &Value) -> Result<(), AnalysisError> {
    let body = value
        .as_object()
        .ok_or_else(|| failure("ANALYSIS_STATE", "expected typed row"))?;
    let names = body
        .keys()
        .map(|n| format!("\"{n}\""))
        .collect::<Vec<_>>()
        .join(",");
    let values = body
        .values()
        .map(|v| match v {
            Value::Null => Ok(SqlValue::Null),
            Value::String(s) => Ok(SqlValue::Text(s.clone())),
            Value::Number(n) if n.is_i64() => Ok(SqlValue::Integer(n.as_i64().unwrap())),
            Value::Number(n) => n
                .as_f64()
                .filter(|v| v.is_finite())
                .map(SqlValue::Real)
                .ok_or_else(|| failure("ANALYSIS_STATE", "nonfinite scalar")),
            Value::Bool(b) => Ok(SqlValue::Integer(i64::from(*b))),
            _ => Err(failure("ANALYSIS_STATE", "state columns must be scalars")),
        })
        .collect::<Result<Vec<_>, _>>()?;
    c.execute(
        &format!(
            "INSERT OR REPLACE INTO {table}({names}) VALUES({})",
            vec!["?"; values.len()].join(",")
        ),
        rusqlite::params_from_iter(values),
    )
    .map_err(sql)?;
    Ok(())
}
pub(crate) fn rows(
    c: &Connection,
    query: &str,
    args: &[&dyn rusqlite::ToSql],
) -> Result<Vec<Value>, AnalysisError> {
    map_rows(c, query, args, Ok)
}

fn map_rows<T>(
    c: &Connection,
    query: &str,
    args: &[&dyn rusqlite::ToSql],
    mut map: impl FnMut(Value) -> Result<T, AnalysisError>,
) -> Result<Vec<T>, AnalysisError> {
    let mut q = c.prepare(query).map_err(sql)?;
    let names = q
        .column_names()
        .iter()
        .map(|n| n.to_string())
        .collect::<Vec<_>>();
    let mut rows = q.query(args).map_err(sql)?;
    let mut out = Vec::new();
    while let Some(row) = rows.next().map_err(sql)? {
        let mut body = serde_json::Map::new();
        for (i, name) in names.iter().enumerate() {
            body.insert(
                name.clone(),
                match row.get_ref(i).map_err(sql)? {
                    rusqlite::types::ValueRef::Null => Value::Null,
                    rusqlite::types::ValueRef::Integer(v) => json!(v),
                    rusqlite::types::ValueRef::Real(v) => json!(v),
                    rusqlite::types::ValueRef::Text(v) => json!(std::str::from_utf8(v)
                        .map_err(|_| failure("ANALYSIS_STATE", "invalid UTF-8"))?),
                    _ => return Err(failure("ANALYSIS_STATE", "unexpected blob")),
                },
            );
        }
        out.push(map(Value::Object(body))?);
    }
    Ok(out)
}
pub(crate) fn state(
    c: &Connection,
    account: i64,
    range: &str,
) -> Result<Option<State>, AnalysisError> {
    rows(
        c,
        "SELECT * FROM analysis_state WHERE account_id=?1 AND range_key=?2",
        &[&account, &range],
    )?
    .pop()
    .map(|v| serde_json::from_value(v).map_err(|e| failure("ANALYSIS_STATE", e.to_string())))
    .transpose()
}

// Pin the WAL reader and rotate dirty_record under the same short writer lock.
// The pinned reader still sees both dirty ranges. Subsequent writers start a
// fresh range, while release/recovery can restore the entire claimed range.
fn pin_claim(
    writer: &Connection,
    source: &Connection,
    account: i64,
    claimed: i64,
    token: &str,
) -> Result<Option<i64>, AnalysisError> {
    crate::writer_scope::immediate(writer, || {
        let observed: Option<i64> = source
            .query_row(
                "SELECT source_version FROM account_analysis
             WHERE account_id=?1 AND running_version=?2 AND running_token=?3
               AND (source_version=?2 OR dirty_record>0)",
                params![account, claimed, token],
                |r| r.get(0),
            )
            .optional()
            .map_err(sql)?;
        if observed.is_some() {
            writer.execute(
                "UPDATE account_analysis SET claimed_dirty=coalesce(min(claimed_dirty,dirty_record),dirty_record),
                    dirty_record=NULL WHERE account_id=?1 AND dirty_record IS NOT NULL",
                [account]).map_err(sql)?;
        }
        Ok(observed)
    })
}

fn owns_claim(
    c: &Connection,
    account: i64,
    version: i64,
    observed: i64,
    token: &str,
) -> Result<bool, AnalysisError> {
    c.prepare_cached(
        "SELECT EXISTS(SELECT 1 FROM account_analysis WHERE account_id=?1
         AND (source_version=?4 OR dirty_record>0) AND running_version=?2 AND running_token=?3)",
    )
    .and_then(|mut statement| {
        statement.query_row(params![account, version, token, observed], |r| r.get(0))
    })
    .map_err(sql)
}

fn compute_while_claimed(
    path: &str,
    account: i64,
    version: i64,
    token: &str,
    compute: impl FnOnce(&Connection, i64) -> Result<(), AnalysisError>,
) -> Result<bool, AnalysisError> {
    let stale = Arc::new(AtomicBool::new(false));
    crate::with_read_snapshot(Path::new(path), |source| {
        let observed = {
            let writer = crate::storage_connection::open_writer(Path::new(path), false)?;
            pin_claim(&writer, source, account, version, token)?
        };
        let Some(observed) = observed else {
            return Ok(false);
        };
        // A snapshot cannot see later commits. Poll a separate autocommit reader
        // even during long SQL statements. Only a confirmed mismatch interrupts.
        let mut live = Mutex::new(crate::storage_connection::open_reader(Path::new(path))?);
        let claim = token.to_owned();
        let cancelled = Arc::clone(&stale);
        let mut checked = Instant::now();
        source.progress_handler(
            2000,
            Some(move || {
                if checked.elapsed() < Duration::from_millis(100) {
                    return false;
                }
                checked = Instant::now();
                if matches!(
                    owns_claim(live.get_mut().unwrap(), account, version, observed, &claim),
                    Ok(false)
                ) {
                    cancelled.store(true, Ordering::Relaxed);
                    return true;
                }
                false
            }),
        );
        let result = compute(source, observed);
        source.progress_handler(0, None::<fn() -> bool>);
        if stale.load(Ordering::Relaxed) {
            return Ok(false);
        }
        result.map(|()| true)
    })
}

/// Calculate in an independent scratch database, then atomically compare and apply only changed days.
pub(crate) fn update(path: &str, request: &Value) -> Result<Value, AnalysisError> {
    let account = request["account_id"]
        .as_i64()
        .filter(|id| *id > 0)
        .ok_or_else(|| failure("INVALID_REQUEST", "account_id must be positive"))?;
    let version = request["expected_source_version"]
        .as_i64()
        .ok_or_else(|| failure("INVALID_REQUEST", "source version is required"))?;
    let token = request["claim_token"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| failure("INVALID_REQUEST", "claim token is required"))?;
    let now = request["computed_at"]
        .as_str()
        .ok_or_else(|| failure("INVALID_REQUEST", "computed_at is required"))?;
    let now = crate::time_us::parse(now).map_err(|e| failure("INVALID_REQUEST", e))?;
    let stage = history::scratch()?;
    let mut completed = None;
    let ready = compute_while_claimed(path, account, version, token, |source, observed| {
        let batch =
            crate::performance::incremental::compute(source, &stage, account, observed, now)?;
        history::save_flows(source, &stage, account)?;
        completed = Some(batch);
        Ok(())
    })?;
    let Some(batch) = completed.filter(|_| ready) else {
        return Ok(json!({"updated":false,"version":version,"account_id":account}));
    };
    let writer = crate::storage_connection::open_writer(Path::new(path), false)?;
    crate::writer_scope::immediate(&writer, || {
        history::publish(&writer, &stage, &batch, version, token)
    })
}

pub(crate) fn query(path: &str, q: &Value) -> Result<Value, AnalysisError> {
    let id = q["account_id"]
        .as_i64()
        .filter(|v| *v > 0)
        .ok_or_else(|| failure("INVALID_REQUEST", "account_id must be positive"))?;
    let key = q["range"].as_str().unwrap_or("all");
    if !["30", "90", "all"].contains(&key) {
        return Err(failure("INVALID_REQUEST", "invalid analysis range"));
    }
    let command = q["command"]
        .as_str()
        .ok_or_else(|| failure("INVALID_REQUEST", "command is required"))?;
    let version = q["version"].as_str().unwrap_or("");
    crate::with_read_snapshot(Path::new(path), |c| match command {
        "status" => status(c, id),
        "chart" => chart(c, id, version, key, q),
        "repairs" => manual_quotes::repairs(c, &read::guard(c, id, version, key)?),
        "quote_gaps" => Ok(json!(manual_quotes::gaps(
            c,
            &read::guard(c, id, version, key)?
        )?)),
        "order_gaps" => external::order_gaps(c, &read::guard(c, id, version, key)?),
        "settlement_preview" => settlement::preview(c, &read::guard(c, id, version, key)?, q),
        "trade_candidates" => external::candidates(c, &read::guard(c, id, version, key)?, q),
        "costs" => costs(c, id, version, key, q),
        "fee_preview" => read::fee_preview(c, read::guard(c, id, version, key)?, q),
        "inputs" => inputs::inputs(c, id, version, key, q),
        "detail" => {
            let record = q["record_id"]
                .as_i64()
                .filter(|v| *v > 0)
                .ok_or_else(|| failure("INVALID_REQUEST", "record_id is required"))?;
            let limit = q["limit"].as_u64().unwrap_or(200);
            if !(1..=500).contains(&limit) {
                return Err(failure("INVALID_REQUEST", "invalid detail page size"));
            }
            let offset = q["offset"].as_u64().unwrap_or(0);
            detail(
                c,
                id,
                version,
                key,
                record,
                limit as usize,
                usize::try_from(offset)
                    .map_err(|_| failure("INVALID_REQUEST", "invalid offset"))?,
            )
        }
        _ => Err(failure("INVALID_REQUEST", "unknown analysis read")),
    })
}
