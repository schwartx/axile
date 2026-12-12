//! Missing prices are scoped to the same canonical observations as the chart.
use super::{failure, read, sql, State};
use crate::{error::AnalysisError, fact_observation, time_us, writer_scope};
use rusqlite::{params, Connection};
use serde::Serialize;
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

#[derive(Serialize)]
pub(super) struct Gap {
    time: String,
    symbol: String,
    record_id: i64,
}

fn range_start(c: &Connection, state: &State) -> Result<i64, AnalysisError> {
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
    Ok(start)
}

pub(super) fn gaps(c: &Connection, state: &State) -> Result<Vec<Gap>, AnalysisError> {
    let mut gaps = Vec::new();
    let start = range_start(c, state)?;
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

#[derive(Serialize)]
struct Repair {
    record_id: i64,
    time: String,
    symbol: Option<String>,
    original: Option<f64>,
    corrected: Option<f64>,
}

// Read original observations only when the editor opens. The chart stays lightweight.
fn rows(c: &Connection, state: &State) -> Result<Vec<Repair>, AnalysisError> {
    let start = range_start(c, state)?;
    let mut prices = BTreeMap::<i64, BTreeSet<String>>::new();
    for gap in gaps(c, state)? {
        prices.entry(gap.record_id).or_default().insert(gap.symbol);
    }
    let mut saved = BTreeMap::<i64, BTreeMap<Option<String>, f64>>::new();
    let mut stmt = c.prepare(
        "SELECT observed_at_us,symbol,price FROM account_manual_quote WHERE account_id=?1 AND observed_at_us>=?2
         UNION ALL SELECT observed_at_us,NULL,total_asset FROM account_manual_asset WHERE account_id=?1 AND observed_at_us>=?2"
    ).map_err(sql)?;
    let mut cursor = stmt.query(params![state.account_id, start]).map_err(sql)?;
    while let Some(row) = cursor.next().map_err(sql)? {
        saved
            .entry(row.get(0).map_err(sql)?)
            .or_default()
            .insert(row.get(1).map_err(sql)?, row.get(2).map_err(sql)?);
    }
    let mut result = Vec::new();
    fact_observation::scan_with_reader(c, state.account_id, start, true, |item| {
        let time = time_us::format(item.time)?;
        let mut corrected = saved.remove(&item.time).unwrap_or_default();
        result.push(Repair {
            record_id: item.id,
            time: time.clone(),
            symbol: None,
            original: item.asset,
            corrected: corrected.remove(&None),
        });
        let mut symbols = prices.remove(&item.id).unwrap_or_default();
        symbols.extend(item.prices.keys().cloned());
        symbols.extend(corrected.keys().flatten().cloned());
        for symbol in symbols {
            let original = item.prices.get(&symbol).copied();
            let symbol = Some(symbol);
            result.push(Repair {
                record_id: item.id,
                time: time.clone(),
                original,
                corrected: corrected.remove(&symbol),
                symbol,
            });
        }
        Ok(())
    })
    .map_err(|e| failure("ANALYSIS_FACTS", e))?;
    Ok(result)
}

pub(super) fn repairs(c: &Connection, state: &State) -> Result<Value, AnalysisError> {
    Ok(json!({"rows":rows(c,state)?}))
}

struct Change {
    time: i64,
    symbol: Option<String>,
    value: Option<f64>,
}

fn changes(c: &Connection, state: &State, q: &Value) -> Result<Vec<Change>, AnalysisError> {
    let mut allowed = rows(c, state)?
        .into_iter()
        .map(|r| ((r.time, r.symbol), r.corrected))
        .collect::<BTreeMap<_, _>>();
    let mut changes = Vec::new();
    for (key, field) in [("quotes", "price"), ("assets", "total_asset")] {
        for row in q[key].as_array().into_iter().flatten() {
            let time = row["time"].as_str().unwrap_or_default();
            let symbol = if key == "quotes" {
                Some(row["symbol"].as_str().unwrap_or_default().to_owned())
            } else {
                None
            };
            let previous = allowed
                .remove(&(time.to_owned(), symbol.clone()))
                .ok_or_else(|| failure("INVALID_REQUEST", "记录不属于当前绩效范围或重复提交"))?;
            let value = match row.get(field) {
                Some(Value::Null) if previous.is_some() => None,
                Some(Value::Number(n)) => Some(
                    n.as_f64()
                        .filter(|v| v.is_finite() && (symbol.is_none() || *v > 0.0))
                        .ok_or_else(|| {
                            failure("INVALID_REQUEST", "行情须为正数，资产须为有效金额")
                        })?,
                ),
                _ => return Err(failure("INVALID_REQUEST", "请填写有效修正值或撤销已有修正")),
            };
            changes.push(Change {
                time: time_us::parse(time).map_err(|e| failure("INVALID_REQUEST", e))?,
                symbol,
                value,
            });
        }
    }
    if changes.is_empty() {
        return Err(failure("INVALID_REQUEST", "没有需要保存的修正"));
    }
    Ok(changes)
}

pub(crate) fn save(path: &str, q: &Value) -> Result<Value, AnalysisError> {
    let account = q["account_id"]
        .as_i64()
        .ok_or_else(|| failure("INVALID_REQUEST", "账户无效"))?;
    let range = q["range"].as_str().unwrap_or("all");
    let version = q["version"].as_str().unwrap_or("");
    // Validate the historical scan outside the writer lock, then recheck the revision.
    let edits = crate::with_read_snapshot(Path::new(path), |c| {
        changes(c, &read::guard(c, account, version, range)?, q)
    })?;
    let c = writer_scope::open_writer(Path::new(path))?;
    writer_scope::immediate(&c, || {
        read::guard(&c, account, version, range)?;
        for edit in edits {
            let t = edit.time;
            match (edit.symbol,edit.value) {
                (Some(symbol),Some(price)) => c.execute(
                    "INSERT INTO account_manual_quote(account_id,observed_at_us,symbol,price) VALUES(?1,?2,?3,?4)
                     ON CONFLICT(account_id,observed_at_us,symbol) DO UPDATE SET price=excluded.price",
                    params![account,t,symbol,price]),
                (Some(symbol),None) => c.execute("DELETE FROM account_manual_quote WHERE account_id=?1 AND observed_at_us=?2 AND symbol=?3",params![account,t,symbol]),
                (None,Some(asset)) => c.execute(
                    "INSERT INTO account_manual_asset(account_id,observed_at_us,total_asset) VALUES(?1,?2,?3)
                     ON CONFLICT(account_id,observed_at_us) DO UPDATE SET total_asset=excluded.total_asset",
                    params![account,t,asset]),
                (None,None) => c.execute("DELETE FROM account_manual_asset WHERE account_id=?1 AND observed_at_us=?2",params![account,t]),
            }.map_err(sql)?;
        }
        c.execute("UPDATE account_analysis SET source_version=source_version+1,dirty_record=0,requested=1,failures=0,retry_at_us=0,error=NULL WHERE account_id=?1",[account]).map_err(sql)?;
        Ok(json!({"status":"pending"}))
    })
}
