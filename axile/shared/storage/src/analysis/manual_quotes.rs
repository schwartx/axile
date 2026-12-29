//! Missing prices are scoped to the same canonical observations as the chart.
use super::{failure, read, sql, State};
use crate::{error::AnalysisError, fact_observation, replay::ReplayLedger, time_us, writer_scope};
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

/// Counts are per observation, not per missing symbol. Both modes can
/// request the same repair, but a quote is entered only once.
pub(super) type Coverage = BTreeMap<&'static str, BTreeMap<String, i64>>;

pub(super) fn gaps(c: &Connection, state: &State) -> Result<Vec<Gap>, AnalysisError> {
    coverage(c, state, &BTreeSet::new(), &mut Coverage::new())
}

pub(super) fn coverage(
    c: &Connection,
    state: &State,
    uncollected: &BTreeSet<i64>,
    counts: &mut Coverage,
) -> Result<Vec<Gap>, AnalysisError> {
    let mut gaps = Vec::new();
    let start = range_start(c, state)?;
    if state.initial_equity.is_some()
        && state.skipped == 0
        && state.target_skipped == 0
        && state.invalid_assets == 0
        && start == state.start
    {
        return Ok(gaps);
    }
    let replay_needed = state.skipped > 0 || state.target_skipped > 0;
    let ledger = |weight| {
        state
            .initial_equity
            .map(|initial| ReplayLedger::new(initial, state.fee_rate, weight))
            .transpose()
            .map_err(|e| failure("ANALYSIS_FACTS", e))
    };
    let mut modes = [
        (
            ledger(false)?,
            ["sized_mark", "sized_trade", "sized_instruction"],
        ),
        (
            ledger(true)?,
            ["target_mark", "target_trade", "target_instruction"],
        ),
    ];
    let replay_start = if replay_needed && state.anchor.is_some() {
        super::state(c, state.account_id, "all")?.unwrap().start
    } else {
        start
    };
    fact_observation::scan(c, state.account_id, replay_start, |item| {
        if item.time < start {
            if !item.session_closed {
                for (ledger, _) in &mut modes {
                    if let Some(ledger) = ledger {
                        ledger.push(&item)?;
                    }
                }
            }
            return Ok(());
        }
        let mut count = |kind| -> Result<(), String> {
            let day = item.day()?;
            *counts.entry(kind).or_default().entry(day).or_default() += 1;
            Ok(())
        };
        if item.time >= state.start && item.asset.is_none() && !uncollected.contains(&item.id) {
            count("asset")?;
        }
        if item.session_closed
            || (state.initial_equity.is_some() && !replay_needed && item.time >= state.start)
        {
            return Ok(());
        }
        let mut missing = BTreeSet::new();
        for (index, (ledger, keys)) in modes.iter_mut().enumerate() {
            let Some(ledger) = ledger.as_mut().filter(|_| item.time >= state.start) else {
                // Before the anchor there are no confirmed simulated holdings.
                for (symbol, &value) in item.replay_target(index == 1).into_iter().flatten() {
                    if value != 0.0
                        && !item.closed_symbols.contains(symbol)
                        && !item.prices.contains_key(symbol)
                    {
                        missing.insert(symbol.clone());
                    }
                }
                continue;
            };
            let step = ledger.push(&item)?;
            if !step.marks.is_empty() {
                count(keys[0])?;
            }
            if !step.trades.is_empty() {
                count(keys[1])?;
            }
            if step.target {
                count(keys[2])?;
            }
            missing.extend(step.marks);
            missing.extend(step.trades);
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

// Keep the latest record at each observation time, as in fact_observation::scan.
// An invalid snapshot or any execution evidence must still surface as a gap.
pub(super) fn uncollected_assets(
    c: &Connection,
    state: &State,
    start: i64,
) -> Result<BTreeSet<i64>, AnalysisError> {
    if state.invalid_assets == 0 && start == state.start {
        return Ok(BTreeSet::new());
    }
    let mut stmt = c.prepare(
        "SELECT e.id FROM executerecord e
         WHERE e.account_id=?1 AND e.result_staged=0 AND e.created_at_us BETWEEN ?2 AND ?3
           AND e.display_status='FAILED' AND e.input_id IS NULL
           AND NOT EXISTS(SELECT 1 FROM executerecord later WHERE later.account_id=e.account_id
               AND later.created_at_us=e.created_at_us AND later.result_staged=0 AND later.id>e.id)
           AND NOT EXISTS(SELECT 1 FROM execution_order WHERE record_id=e.id)
           AND NOT EXISTS(SELECT 1 FROM account_trade t WHERE t.account_id=e.account_id AND t.execution_id=e.execution_id)
           AND NOT EXISTS(SELECT 1 FROM execution_symbol_result WHERE record_id=e.id)
           AND NOT EXISTS(SELECT 1 FROM business_asset_binding WHERE record_id=e.id)
           AND NOT EXISTS(SELECT 1 FROM execution_asset_reference WHERE record_id=e.id)
           AND NOT EXISTS(SELECT 1 FROM account_manual_asset WHERE account_id=e.account_id AND observed_at_us=e.created_at_us)",
    ).map_err(sql)?;
    let rows = stmt
        .query_map(params![state.account_id, start, state.last_time], |row| {
            row.get(0)
        })
        .map_err(sql)?;
    rows.collect::<Result<_, _>>().map_err(sql)
}

#[derive(Serialize)]
struct Repair {
    record_id: i64,
    time: String,
    symbol: Option<String>,
    original: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reconstructed: Option<f64>,
    corrected: Option<f64>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    uncollected: bool,
}

// Read original observations only when the editor opens. The chart stays lightweight.
fn rows(c: &Connection, state: &State) -> Result<Vec<Repair>, AnalysisError> {
    let start = range_start(c, state)?;
    let uncollected = uncollected_assets(c, state, start)?;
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
            reconstructed: if item.asset.is_none() && state.broker_type == "ctp" {
                crate::ctp_fees::reconstruction::equity(c, state.account_id, item.id, item.time)?
            } else {
                None
            },
            corrected: corrected.remove(&None),
            uncollected: uncollected.contains(&item.id),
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
                reconstructed: None,
                corrected: corrected.remove(&symbol),
                uncollected: false,
                symbol,
            });
        }
        Ok(())
    })
    .map_err(|e| failure("ANALYSIS_FACTS", e))?;
    Ok(result)
}

pub(super) fn repairs(c: &Connection, state: &State) -> Result<Value, AnalysisError> {
    let mut rows = json!(rows(c, state)?);
    for (record_id, time, fee) in fee_rows(c, state)? {
        let mut row = json!(fee);
        row["record_id"] = json!(record_id);
        row["time"] = json!(time_us::format(time).map_err(|e| failure("ANALYSIS_FACTS", e))?);
        rows.as_array_mut().unwrap().push(row);
    }
    let trades = if state.broker_type == "ctp" {
        Some(super::external::saved(
            c,
            state.account_id,
            i64::MIN,
            i64::MAX,
        )?)
    } else {
        None
    };
    let start = time_us::local_datetime(range_start(c, state)?)
        .map_err(|e| failure("ANALYSIS_TIME", e))?
        .date();
    Ok(
        json!({"rows":rows,"trades":trades,"settlement_start":start,"broker_type":state.broker_type}),
    )
}

fn fee_rows(
    c: &Connection,
    state: &State,
) -> Result<Vec<(i64, i64, crate::ctp_fees::Fee)>, AnalysisError> {
    let mut stmt=c.prepare("SELECT e.id,e.created_at_us FROM executerecord e WHERE e.account_id=?1 AND e.broker_type='ctp' AND e.result_staged=0 AND e.created_at_us BETWEEN ?2 AND ?3 AND EXISTS (SELECT 1 FROM account_trade t WHERE t.account_id=e.account_id AND t.execution_id=e.execution_id) ORDER BY e.created_at_us,e.id").map_err(sql)?;
    let mut cursor = stmt
        .query(params![
            state.account_id,
            range_start(c, state)?,
            state.last_time
        ])
        .map_err(sql)?;
    let mut result = Vec::new();
    while let Some(row) = cursor.next().map_err(sql)? {
        let record = row.get(0).map_err(sql)?;
        let time: i64 = row.get(1).map_err(sql)?;
        for fee in crate::ctp_fees::resolve(c, record).map_err(sql)? {
            result.push((record, time, fee));
        }
    }
    Ok(result)
}

struct FeeEdit {
    record: i64,
    key: String,
    amount: Option<f64>,
}
fn fee_changes(c: &Connection, state: &State, q: &Value) -> Result<Vec<FeeEdit>, AnalysisError> {
    let Some(edits) = q["fees"].as_array().filter(|e| !e.is_empty()) else {
        return Ok(Vec::new());
    };
    let mut allowed = fee_rows(c, state)?
        .into_iter()
        .map(|(id, _, fee)| ((id, fee.fee_key), fee.corrected))
        .collect::<BTreeMap<_, _>>();
    edits
        .iter()
        .map(|edit| {
            let record = edit["record_id"].as_i64().unwrap_or_default();
            let key = edit["fee_key"].as_str().unwrap_or_default().to_owned();
            let previous = allowed
                .remove(&(record, key.clone()))
                .ok_or_else(|| failure("INVALID_REQUEST", "手续费不属于当前绩效范围或重复提交"))?;
            let amount = match edit.get("amount") {
                Some(Value::Null) if previous.is_some() => None,
                Some(v) if v.as_f64().is_some_and(f64::is_finite) => v.as_f64(),
                _ => return Err(failure("INVALID_REQUEST", "请填写有效手续费或撤销已有修正")),
            };
            Ok(FeeEdit {
                record,
                key,
                amount,
            })
        })
        .collect()
}

struct Change {
    time: i64,
    symbol: Option<String>,
    value: Option<f64>,
}

fn changes(c: &Connection, state: &mut State, q: &Value) -> Result<Vec<Change>, AnalysisError> {
    if !["quotes", "assets"]
        .iter()
        .any(|k| q[*k].as_array().is_some_and(|edits| !edits.is_empty()))
    {
        return Ok(Vec::new());
    }
    super::window::stats(c, state)?;
    let mut allowed = if q["automatic"] == true {
        gaps(c, state)?
            .into_iter()
            .map(|r| ((r.time, Some(r.symbol)), None))
            .collect::<BTreeMap<_, _>>()
    } else {
        rows(c, state)?
            .into_iter()
            .map(|r| ((r.time, r.symbol), r.corrected))
            .collect()
    };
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

    Ok(changes)
}

// 与交易受理共用写事务的互斥边界，避免空闲检查后交易先受理。
fn check_repair(c: &Connection, account: i64, q: &Value) -> Result<(), AnalysisError> {
    if q["instance_id"].is_string() {
        crate::receipts::check_owner(c, q)?;
        super::income::check_config(c, account, q["config_key"].as_str().unwrap_or_default())?;
    } else {
        let local: bool = c
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM account WHERE id=? AND archived_at_us IS NOT NULL)",
                params![account],
                |row| row.get(0),
            )
            .map_err(sql)?;
        if !local || q["automatic"] == true {
            return Err(failure(
                "ACCOUNT_CONFLICT",
                "账户状态已变化，请重新打开修复窗口",
            ));
        }
    }
    if crate::receipts::busy(c, account)? {
        return Err(failure("ACCOUNT_BUSY", "账户正忙，暂时无法修复历史数据"));
    }
    Ok(())
}

pub fn save(path: &str, q: &Value) -> Result<Value, AnalysisError> {
    let account = q["account_id"]
        .as_i64()
        .ok_or_else(|| failure("INVALID_REQUEST", "账户无效"))?;
    let range = q["range"].as_str().unwrap_or("all");
    let version = q["version"].as_str().unwrap_or("");
    // Validate the historical scan outside the writer lock, then recheck the revision.
    let (edits, fees) = crate::with_read_snapshot(Path::new(path), |c| {
        let mut state = read::guard(c, account, version, range)?;
        Ok((changes(c, &mut state, q)?, fee_changes(c, &state, q)?))
    })?;
    let trade_edits = ["trades", "remove_trades"]
        .iter()
        .any(|k| q[*k].as_array().is_some_and(|v| !v.is_empty()));
    let settlements = q["settlements"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    if edits.is_empty() && fees.is_empty() && !trade_edits && settlements.is_empty() {
        return Err(failure("INVALID_REQUEST", "没有需要保存的修正"));
    }
    let c = writer_scope::open_writer(Path::new(path))?;
    writer_scope::immediate(&c, || {
        check_repair(&c, account, q)?;
        let state = read::guard(&c, account, version, range)?;
        if trade_edits {
            super::external::save(&c, &state, q)?;
        }
        if !settlements.is_empty() {
            if state.broker_type == "ctp" {
                super::settlement::apply(&c, &state, settlements, q)?;
            } else {
                super::income::apply(&c, &state, settlements, q)?;
            }
        }
        for edit in fees {
            crate::transfer_ops::corrections::record(
                &c,
                "account_manual_fee",
                json!([edit.record, edit.key]),
                0,
                edit.amount.is_none(),
            )?;
            if let Some(amount) = edit.amount {
                c.execute("INSERT INTO account_manual_fee(record_id,fee_key,amount) VALUES(?1,?2,?3) ON CONFLICT(record_id,fee_key) DO UPDATE SET amount=excluded.amount",params![edit.record,edit.key,amount]).map_err(sql)?;
            } else {
                c.execute(
                    "DELETE FROM account_manual_fee WHERE record_id=?1 AND fee_key=?2",
                    params![edit.record, edit.key],
                )
                .map_err(sql)?;
            }
        }
        for edit in edits {
            let t = edit.time;
            let (table, key) = match &edit.symbol {
                Some(symbol) => ("account_manual_quote", json!([account, t, symbol])),
                None => ("account_manual_asset", json!([account, t])),
            };
            crate::transfer_ops::corrections::record(&c, table, key, t, edit.value.is_none())?;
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
