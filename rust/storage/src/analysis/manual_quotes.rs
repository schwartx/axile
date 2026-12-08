//! Missing prices are scoped to the same canonical observations as the chart.
use super::{failure, read, sql, State};
use crate::{error::AnalysisError, fact_observation, time_us, writer_scope};
use rusqlite::{params, Connection};
use serde::Serialize;
use serde_json::{json, Value};
use std::{collections::BTreeSet, path::Path};

#[derive(Serialize)]
pub(super) struct Gap {
    time: String,
    symbol: String,
    record_id: i64,
}

pub(super) fn gaps(c: &Connection, state: &State) -> Result<Vec<Gap>, AnalysisError> {
    let mut gaps = Vec::new();
    // Include gaps preceding the first priced baseline in the requested time range.
    let first: Option<i64> = c
        .query_row(
            "SELECT min(created_at_us) FROM executerecord WHERE account_id=?1 AND result_staged=0",
            [state.account_id],
            |r| r.get(0),
        )
        .map_err(sql)?;
    let cutoff = match state.range_key.as_str() {
        "30" => state
            .last_time
            .map(|v| v.saturating_sub(30 * 86_400_000_000)),
        "90" => state
            .last_time
            .map(|v| v.saturating_sub(90 * 86_400_000_000)),
        _ => first,
    };
    let start = first
        .unwrap_or(state.start)
        .max(cutoff.unwrap_or(state.start))
        .min(state.start);
    if state.missing_price == 0 && state.target_missing_price == 0 && start == state.start {
        return Ok(gaps);
    }
    let mut previous = [BTreeSet::new(), BTreeSet::new()];
    fact_observation::scan(c, state.account_id, start, |item| {
        if item.time == state.start {
            previous.iter_mut().for_each(BTreeSet::clear);
        }
        if item.session_closed {
            return Ok(());
        }
        let mut missing = BTreeSet::new();
        for (index, held) in previous.iter_mut().enumerate() {
            if let Some(target) = item.replay_target(index == 1) {
                let absent: BTreeSet<_> =
                    item.missing_symbols(target, held.iter()).cloned().collect();
                if absent.is_empty() || item.quantity_target {
                    item.advance_symbols(target, held);
                }
                missing.extend(absent);
            }
        }
        for symbol in missing {
            gaps.push(Gap {
                time: time_us::format(item.time)?,
                symbol,
                record_id: item.id,
            });
        }
        Ok(())
    })
    .map_err(|e| failure("ANALYSIS_FACTS", e))?;
    Ok(gaps)
}

pub(crate) fn save(path: &str, q: &Value) -> Result<Value, AnalysisError> {
    let account = q["account_id"]
        .as_i64()
        .ok_or_else(|| failure("INVALID_REQUEST", "账户无效"))?;
    let range = q["range"].as_str().unwrap_or("all");
    let version = q["version"].as_str().unwrap_or("");
    let rows = q["quotes"]
        .as_array()
        .filter(|r| !r.is_empty())
        .ok_or_else(|| failure("INVALID_REQUEST", "请填写行情价"))?;
    // Validate the potentially long historical scan outside the SQLite writer lock.
    let mut allowed = crate::with_read_snapshot(Path::new(path), |c| {
        let state = read::guard(c, account, version, range)?;
        Ok(gaps(c, &state)?
            .into_iter()
            .map(|g| (g.time, g.symbol))
            .collect::<BTreeSet<_>>())
    })?;
    let mut quotes = Vec::new();
    for row in rows {
        let symbol = row["symbol"].as_str().unwrap_or("");
        let time = row["time"].as_str().unwrap_or("");
        let price = crate::fact_prices::positive(row["price"].as_f64())
            .ok_or_else(|| failure("INVALID_REQUEST", "行情价须为正数"))?;
        if !allowed.remove(&(time.into(), symbol.into())) {
            return Err(failure("INVALID_REQUEST", "只能补录当前缺失的行情"));
        }
        quotes.push((
            time_us::parse(time).map_err(|e| failure("INVALID_REQUEST", e))?,
            symbol,
            price,
        ));
    }
    let c = writer_scope::open_writer(Path::new(path))?;
    writer_scope::immediate(&c, || {
        read::guard(&c, account, version, range)?;
        for (time, symbol, price) in quotes {
            c.execute("INSERT INTO account_manual_quote(account_id,observed_at_us,symbol,price) VALUES(?1,?2,?3,?4)",params![account,time,symbol,price]).map_err(sql)?;
        }
        c.execute("UPDATE account_analysis SET source_version=source_version+1,dirty_record=0,requested=1,failures=0,retry_at_us=0,error=NULL WHERE account_id=?1",[account]).map_err(sql)?;
        Ok(json!({"status":"pending"}))
    })
}
