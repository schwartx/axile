//! Current contribution balances; current-day marking is reversible without replaying its fills.
use super::multipliers::Multipliers;
use super::{self as store, failure, sql, State};
use crate::{
    contributions::{self, Fill},
    error::AnalysisError,
    result_reader::Point,
};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::BTreeMap;
#[derive(Default, Clone, Serialize, Deserialize)]
struct Balance {
    account_id: i64,
    range_key: String,
    symbol: String,
    product: String,
    initial: Option<f64>,
    quantity: f64,
    cash: f64,
    fee: f64,
    fee_missing: i64,
    issues: i64,
    trades: i64,
    before_quantity: f64,
    before_initial: Option<f64>,
    before_cash: f64,
    before_issues: i64,
}
fn new_balance(s: &State, symbol: &str, product: &str) -> Balance {
    Balance {
        account_id: s.account_id,
        range_key: s.range_key.clone(),
        symbol: symbol.into(),
        product: product.into(),
        initial: (s.initial_known == 1).then_some(0.0),
        ..Default::default()
    }
}
fn apply(p: &mut Balance, t: &Fill, currency: Option<&str>) {
    p.trades += 1;
    if let Some(q) = t.quantity {
        p.quantity += q;
    } else {
        p.issues += 1;
    }
    if let Some(v) = t.amount {
        p.cash += v;
    } else {
        p.issues += 1;
    }
    if t.converted_currency
        .as_deref()
        .is_some_and(|v| Some(v) != currency)
    {
        p.issues += 1;
    }
    if let Some(f) = t
        .fee
        .filter(|_| t.currency.as_deref() == currency && currency.is_some())
    {
        p.fee += f;
    } else {
        p.fee_missing += 1;
    }
}

pub(crate) fn advance(
    source: &Connection,
    stage: &Connection,
    s: &mut State,
    points: &[Point],
    reset: bool,
) -> Result<(), AnalysisError> {
    let Some(baseline) = s.baseline_time else {
        return Ok(());
    };
    let mut balances = BTreeMap::<String, Balance>::new();
    if !reset {
        for row in store::rows(
            source,
            "SELECT * FROM analysis_contribution_state WHERE account_id=?1 AND range_key=?2",
            &[&s.account_id, &s.range_key],
        )? {
            let b: Balance = serde_json::from_value(row)
                .map_err(|e| failure("ANALYSIS_STATE", e.to_string()))?;
            balances.insert(b.symbol.clone(), b);
        }
    }
    if reset {
        let (currency, positions) = contributions::positions(
            source,
            s.account_id,
            s.baseline_id,
            baseline,
            &s.trade_channel,
        )?;
        s.contribution_currency = currency;
        s.initial_known = i64::from(positions.is_some());
        if let Some(positions) = positions {
            for (symbol, p) in positions {
                let mut b = new_balance(s, &symbol, &p.product);
                b.initial = p.value;
                b.quantity = p.quantity;
                balances.insert(symbol, b);
            }
        } else {
            let mut b = new_balance(s, "[unknown]", "未归因持仓");
            b.issues = 1;
            balances.insert(b.symbol.clone(), b);
        }
        s.contribution_time = s.baseline_time;
        s.contribution_day = None;
    }
    let window = s.range_key != "all";
    let after = if reset && !window {
        None
    } else {
        s.contribution_time
    };
    let until = points
        .last()
        .map_or(s.contribution_time.unwrap_or(baseline), |p| p.observed_at);
    let mut multipliers =
        Multipliers::load(source, s.account_id, after, until, window).map_err(sql)?;
    let mut query = source
        .prepare(&contributions::fills_sql(false))
        .map_err(sql)?;
    let mut first = source
        .prepare(&contributions::fills_sql(true))
        .map_err(sql)?;
    for point in points {
        let cutoff = point.observed_at;
        let after = s.contribution_time.unwrap_or(i64::MIN);
        if cutoff < after {
            return Err(failure(
                "ANALYSIS_ORDER",
                "contribution time moved backwards",
            ));
        }
        if cutoff == after && s.contribution_day.is_some() {
            continue;
        }
        let same_day = s.contribution_day.as_deref() == Some(point.date.as_str());
        if same_day {
            for b in balances.values_mut() {
                b.quantity = b.before_quantity;
                b.initial = b.before_initial;
                b.cash = b.before_cash;
                b.issues = b.before_issues;
            }
        }
        apply_fills(
            source,
            &mut query,
            &mut first,
            &mut multipliers,
            s,
            &mut balances,
            &after,
            &cutoff,
        )?;
        let trades = super::external::effective(source, s, after, cutoff)?;
        if !trades.is_empty() {
            for t in &trades {
                let product = contributions::product(
                    &s.trade_channel,
                    &t.symbol,
                    &json!({"exchange_id":t.exchange}),
                );
                let b = balances
                    .entry(t.symbol.clone())
                    .or_insert_with(|| new_balance(s, &t.symbol, &product));
                let quantity = if t.direction == "BUY" {
                    t.volume
                } else {
                    -t.volume
                };
                b.quantity += quantity;
                b.trades += 1;
                let amount = quantity * t.price * t.multiplier;
                if let Some(h) = &t.history {
                    if s.contribution_currency.as_deref() != Some(h.value_currency.as_str()) {
                        b.issues += 1;
                        b.fee_missing += 1;
                        continue;
                    }
                    b.cash -= amount * h.rate;
                    if h.fee_currency == h.value_currency {
                        b.fee += h.fee;
                    } else if h.fee_currency == h.price_currency {
                        b.fee += h.fee * h.rate;
                    } else {
                        b.fee_missing += 1;
                    }
                } else {
                    b.cash -= amount;
                    b.fee_missing += 1;
                }
            }
            if s.trade_channel == "ctp" && s.contribution_currency.as_deref() == Some("CNY") {
                for (symbol, (amount, count)) in
                    crate::ctp_fees::external_fees(source, s.account_id, &trades)?
                {
                    let b = balances.get_mut(&symbol).expect("external trade balance");
                    b.fee += amount;
                    b.fee_missing -= count;
                }
            }
        }
        mark(source, stage, s, &mut balances, point)?;
        s.contribution_time = Some(cutoff);
        s.contribution_day = Some(point.date.clone());
    }
    if !window {
        multipliers.save(stage).map_err(sql)?;
    }
    for b in balances.values() {
        store::put(
            stage,
            "analysis_contribution_state",
            &serde_json::to_value(b).map_err(|e| failure("ANALYSIS_STATE", e.to_string()))?,
        )?;
    }
    Ok(())
}

fn apply_fills(
    source: &Connection,
    query: &mut rusqlite::Statement<'_>,
    first: &mut rusqlite::Statement<'_>,
    multipliers: &mut Multipliers<'_>,
    s: &State,
    balances: &mut BTreeMap<String, Balance>,
    after: &i64,
    cutoff: &i64,
) -> Result<(), AnalysisError> {
    let mut fills = query
        .query(params![s.account_id, after, cutoff])
        .map_err(sql)?;
    let mut current = None;
    let mut resolved = BTreeMap::new();
    let mut seen = BTreeMap::<String, usize>::new();
    while let Some(row) = fills.next().map_err(sql)? {
        let t = contributions::fill(
            row,
            &s.trade_channel,
            multipliers.resolve(row).map_err(sql)?,
        )
        .map_err(sql)?;
        let b = balances
            .entry(t.symbol.clone())
            .or_insert_with(|| new_balance(s, &t.symbol, &t.product));
        if let Some(id) =
            t.id.as_ref()
                .filter(|id| !matches!(id.as_str(), "null" | "\"\""))
        {
            let original = first
                .query_row(
                    params![
                        s.account_id,
                        i64::MIN,
                        t.symbol,
                        id,
                        t.trading_day,
                        t.exchange_id
                    ],
                    |r| {
                        if r.get::<_, i64>(14)? == row.get::<_, i64>(14)?
                            && r.get::<_, String>(15)? == row.get::<_, String>(15)?
                        {
                            return Ok(None);
                        }
                        contributions::fill(r, &s.trade_channel, multipliers.resolve(r)?).map(Some)
                    },
                )
                .optional()
                .map_err(sql)?
                .flatten();
            if let Some(prior) = original {
                if (
                    t.quantity,
                    t.amount,
                    t.fee,
                    &t.currency,
                    &t.converted_currency,
                ) != (
                    prior.quantity,
                    prior.amount,
                    prior.fee,
                    &prior.currency,
                    &prior.converted_currency,
                ) {
                    b.issues += 1;
                }
                continue;
            }
        } else {
            b.issues += 1;
        }
        apply(b, &t, s.contribution_currency.as_deref());
        if s.trade_channel == "ctp" && t.fee.is_none() {
            let record = row.get::<_, i64>(14).map_err(sql)?;
            if current != Some(record) {
                resolved = crate::ctp_fees::by_path(source, record).map_err(sql)?;
                current = Some(record);
                seen.clear();
            }
            let path = row.get::<_, String>(15).map_err(sql)?;
            if let Some(group) = resolved.get(&path) {
                let count = seen.entry(group.id.clone()).or_default();
                *count += 1;
                if *count == group.count
                    && Some(&group.currency) == s.contribution_currency.as_ref()
                {
                    b.fee += group.amount;
                    b.fee_missing -= group.count as i64;
                }
            }
        }
    }
    Ok(())
}

fn mark(
    source: &Connection,
    stage: &Connection,
    s: &mut State,
    balances: &mut BTreeMap<String, Balance>,
    point: &Point,
) -> Result<(), AnalysisError> {
    let (currency, current) = contributions::positions(
        source,
        s.account_id,
        point.record_id,
        point.observed_at,
        &s.trade_channel,
    )?;
    if s.contribution_currency.is_none() && current.is_some() {
        s.contribution_currency = currency.clone();
    }
    if let Some(current) = &current {
        for (symbol, p) in current {
            balances
                .entry(symbol.clone())
                .or_insert_with(|| new_balance(s, symbol, &p.product));
        }
    }
    for b in balances.values_mut() {
        b.before_quantity = b.quantity;
        b.before_initial = b.initial;
        b.before_cash = b.cash;
        b.before_issues = b.issues;
        let value = if let Some(current) = &current {
            let actual = current.get(&b.symbol);
            let quantity = actual.map_or(0.0, |p| p.quantity);
            if (quantity - b.quantity).abs() > 1e-8 {
                b.issues += 1;
            }
            b.quantity = quantity;
            actual.map_or(Some(0.0), |p| p.value)
        } else {
            b.issues += 1;
            None
        };
        let value = value
            .filter(|v| v.is_finite() && currency == s.contribution_currency && currency.is_some());
        if value.is_none() {
            b.issues += 1;
        }
        if b.initial.is_none() && value.is_some() && b.symbol != "[unknown]" {
            b.initial = value;
            b.cash = 0.0;
            b.issues += 1;
        }
        let gross = value
            .zip(b.initial)
            .map(|(v, i)| b.cash + v - i)
            .filter(|v| v.is_finite());
        store::put(
            stage,
            "analysis_contribution_day",
            &json!({"account_id":s.account_id,"range_key":s.range_key,"day":point.date,"symbol":b.symbol,"product":b.product,"currency":s.contribution_currency,"gross_pnl":gross,"fee":b.fee,"fee_missing":b.fee_missing,"issues":b.issues,"trades":b.trades}),
        )?;
    }
    Ok(())
}
