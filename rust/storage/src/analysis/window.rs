//! Projection of the continuous book. The anchor may lie inside a trading day.
use super::{failure, rows, sql, State};
use crate::error::AnalysisError;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};

pub(super) fn project(c: &Connection, mut s: State, key: &str) -> Result<State, AnalysisError> {
    let days = match key {
        "30" => 30,
        "90" => 90,
        _ => return Ok(s),
    };
    s.range_key = key.into();
    let (Some(first), Some(last)) = (s.baseline_time, s.last_time) else {
        return Ok(s);
    };
    let cutoff = last.saturating_sub(days * 86_400_000_000);
    if cutoff <= first {
        return Ok(s);
    }
    let anchor = c
        .query_row(
            "SELECT observed_at_us,record_id,execution_id,asset,executable,target
        FROM analysis_observation WHERE account_id=?1 AND observed_at_us>?2 AND observed_at_us<=?3
        AND asset>0 ORDER BY observed_at_us DESC LIMIT 1",
            params![s.account_id, first, cutoff],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, Option<i64>>(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get::<_, Option<f64>>(4)?,
                    r.get::<_, Option<f64>>(5)?,
                ))
            },
        )
        .optional()
        .map_err(sql)?;
    let Some((time, id, execution, asset, mut a, mut b)) = anchor else {
        return Ok(s);
    };
    if id.is_none() {
        // A manual refresh or settlement changes only live equity. Carry the
        // last simulated balances at this instant, never a later daily close.
        (a, b) = c
            .query_row(
                "SELECT executable,target FROM analysis_observation WHERE account_id=?1
             AND observed_at_us<?2 AND record_id IS NOT NULL ORDER BY observed_at_us DESC LIMIT 1",
                params![s.account_id, time],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(sql)?
            .unwrap_or_default();
    }
    s.start = time;
    s.baseline_time = Some(time);
    s.baseline_id = id;
    s.baseline_execution = execution;
    s.baseline_asset = asset;
    let opening = |v: Option<f64>, start: Option<i64>| {
        v.or_else(|| s.initial_equity.filter(|_| start.is_none_or(|t| t > time)))
    };
    s.anchor = Some([opening(a, s.executable_start), opening(b, s.target_start)]);
    let stats=rows(c,"SELECT count(*) AS n,sum(asset IS NULL) AS invalid,sum(used) AS used,
        sum(target_used) AS target_used,sum(missing_target) AS mt,sum(missing_price) AS mp,
        sum(target_missing_target) AS tt,sum(target_missing_price) AS tp,sum(fallback) AS fallback,
        min(observed_at_us) FILTER(WHERE missing_target OR missing_price) AS first_skip,
        max(observed_at_us) FILTER(WHERE missing_target OR missing_price) AS last_skip,
        min(observed_at_us) FILTER(WHERE target_missing_target OR target_missing_price) AS first_target,
        max(observed_at_us) FILTER(WHERE target_missing_target OR target_missing_price) AS last_target
        FROM analysis_observation WHERE account_id=?1 AND observed_at_us>=?2",&[&s.account_id,&time])?.remove(0);
    let count = |k: &str| stats[k].as_i64().unwrap_or(0);
    s.observations = count("n");
    s.invalid_assets = count("invalid");
    s.used = count("used");
    s.target_used = count("target_used");
    s.missing_target = count("mt");
    s.missing_price = count("mp");
    s.target_missing_target = count("tt");
    s.target_missing_price = count("tp");
    s.skipped = s.missing_price + s.missing_target;
    s.target_skipped = s.target_missing_price + s.target_missing_target;
    s.fallback_count = count("fallback");
    s.skip_first = stats["first_skip"].as_i64();
    s.skip_last = stats["last_skip"].as_i64();
    s.target_skip_first = stats["first_target"].as_i64();
    s.target_skip_last = stats["last_target"].as_i64();
    Ok(s)
}

pub(crate) fn opening(
    c: &Connection,
    account: i64,
    start: i64,
) -> Result<Option<axile_analysis_core::equity::Opening>, AnalysisError> {
    let raw: Option<String> = c
        .query_row(
            "SELECT holdings FROM analysis_observation WHERE account_id=?1
             AND observed_at_us<=?2 AND record_id IS NOT NULL ORDER BY observed_at_us DESC LIMIT 1",
            params![account, start],
            |row| row.get(0),
        )
        .optional()
        .map_err(sql)?
        .flatten();
    raw.map(|data| {
        serde_json::from_str(&data)
            .map(|holdings| axile_analysis_core::equity::Opening {
                time: start,
                holdings,
            })
            .map_err(|e| failure("ANALYSIS_STATE", e.to_string()))
    })
    .transpose()
}

pub(super) fn rebase(s: &State, points: &mut [Value]) {
    let Some(bases) = s.anchor else { return };
    for (i, p) in points.iter_mut().enumerate() {
        let live = p["account_equity"]
            .as_f64()
            .zip(s.baseline_asset)
            .map(|(v, b)| v / b - 1.0);
        p["account_return"] = json!(live);
        if i == 0 {
            p["account_daily_return"] = json!(live);
        }
        for (base, key, daily) in [
            (bases[0], "portfolio_return", "portfolio_daily_return"),
            (
                bases[1],
                "target_portfolio_return",
                "target_portfolio_daily_return",
            ),
        ] {
            let value = p[key]
                .as_f64()
                .zip(s.initial_equity)
                .zip(base.filter(|v| *v > 0.0))
                .map(|((r, initial), capital)| (1.0 + r) * initial / capital - 1.0);
            p[key] = json!(value);
            if i == 0 {
                p[daily] = json!(value);
            }
        }
        p["difference"] = json!(live.zip(p["portfolio_return"].as_f64()).map(|(a, b)| a - b));
    }
}

// Between the intraday anchor and the first close there may be several fills.
// Derive only this stub, then subtract the opening balance from cumulative rows.
pub(super) fn contributions(c: &Connection, s: &State) -> Result<Vec<Value>, AnalysisError> {
    let mut data=rows(c,"SELECT d.day,d.symbol,d.product,d.currency,d.gross_pnl,d.fee,d.fee_missing,d.issues,d.trades
        FROM analysis_contribution_day d JOIN analysis_day a USING(account_id,range_key,day)
        WHERE d.account_id=?1 AND d.range_key='all' AND a.observed_at_us>=?2 ORDER BY d.day,d.symbol",
        &[&s.account_id,&s.baseline_time])?;
    if s.anchor.is_none() || data.is_empty() {
        return Ok(data);
    }
    let first = rows(
        c,
        "SELECT * FROM analysis_day WHERE account_id=?1 AND range_key='all' AND observed_at_us>=?2
        ORDER BY day LIMIT 1",
        &[&s.account_id, &s.baseline_time],
    )?
    .pop()
    .ok_or_else(|| failure("ANALYSIS_STATE", "missing first day"))?;
    let point = crate::performance::incremental::point(first)?;
    let stage = super::history::scratch()?;
    let mut boundary = s.clone();
    super::contribution::advance(c, &stage, &mut boundary, std::slice::from_ref(&point), true)?;
    let stub = rows(&stage, "SELECT * FROM analysis_contribution_day", &[])?;
    let mut offsets = std::collections::BTreeMap::new();
    for row in data.iter().take_while(|v| v["day"] == point.date) {
        let partial = stub.iter().find(|x| x["symbol"] == row["symbol"]);
        let mut offset = row.clone();
        if let Some(partial) = partial {
            subtract(&mut offset, partial);
        }
        offsets.insert(row["symbol"].as_str().unwrap().to_owned(), offset);
    }
    for row in &mut data {
        if let Some(offset) = offsets.get(row["symbol"].as_str().unwrap()) {
            subtract(row, offset);
        }
    }
    Ok(data)
}

fn subtract(row: &mut Value, base: &Value) {
    for k in ["gross_pnl", "fee"] {
        row[k] = json!(row[k].as_f64().zip(base[k].as_f64()).map(|(v, b)| v - b));
    }
    for k in ["trades", "fee_missing", "issues"] {
        row[k] = json!(row[k].as_i64().unwrap_or(0) - base[k].as_i64().unwrap_or(0));
    }
}
