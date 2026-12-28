//! CTP commission is cumulative within a trading day. Match the two broker
//! observations against fill counters, never two adjacent chart points.
pub(crate) mod reconstruction;

use axile_analysis_core::cost::GroupFee;
use rusqlite::{Connection, OptionalExtension};
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Position {
    symbol: String,
    exchange: String,
    hedge: String,
    long: bool,
}

fn text<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value[key].as_str().filter(|s| !s.is_empty())
}

fn number(value: &Value, key: &str) -> Option<f64> {
    value[key].as_f64().filter(|x| x.is_finite())
}

impl Position {
    fn new(symbol: &str, row: &Value, long: bool) -> Option<Self> {
        Some(Self {
            symbol: symbol.into(),
            exchange: text(row, "exchange_id")?.into(),
            hedge: text(row, "hedge_flag")?.into(),
            long,
        })
    }
}

#[derive(Default, Clone, Copy)]
struct Totals {
    volume: f64,
    opened: f64,
    closed: f64,
    open_amount: f64,
    close_amount: f64,
    fee: f64,
    multiplier: Option<f64>,
    valuation: Option<(f64, f64)>,
}

impl Totals {
    fn add(&mut self, v: &Value, multiplier: Option<f64>) -> Option<()> {
        let volume = number(v, "volume")?;
        if volume > 0.0 {
            let previous = if self.volume == 0.0 {
                Some((0., 0.))
            } else {
                self.valuation
            };
            self.valuation = previous.and_then(|(cost, profit)| {
                Some((
                    cost + number(v, "position_cost")?,
                    profit + number(v, "position_profit")?,
                ))
            });
        }
        self.volume += volume;
        self.opened += number(v, "open_volume")?;
        self.closed += number(v, "close_volume")?;
        self.open_amount += number(v, "open_amount")?;
        self.close_amount += number(v, "close_amount")?;
        self.fee += number(v, "commission")?;
        self.multiplier = multiplier.or(self.multiplier);
        Some(())
    }
}

struct Snapshot {
    day: String,
    currency: String,
    time: i64,
    commission: Option<f64>,
    equity: Option<f64>,
    positions: BTreeMap<Position, Option<Totals>>,
    complete: bool,
}

impl Snapshot {
    fn add(&mut self, symbol: &str, direction: &str, native: &Value, multiplier: Option<f64>) {
        let long = match direction {
            "多头" | "LONG" | "long" => true,
            "空头" | "SHORT" | "short" => false,
            _ => {
                self.complete = false;
                return;
            }
        };
        let Some(key) = Position::new(symbol, native, long) else {
            self.complete = false;
            return;
        };
        let entry = self.positions.entry(key).or_insert(Some(Totals::default()));
        if text(native, "trading_day") != Some(&self.day)
            || entry
                .as_mut()
                .and_then(|t| t.add(native, multiplier))
                .is_none()
        {
            *entry = None;
            self.complete = false;
        }
    }
}

fn snapshot(c: &Connection, record: i64, before: bool) -> rusqlite::Result<Option<Snapshot>> {
    let mut query = c.prepare_cached(
        "SELECT s.asset_id,s.currency,s.update_time_us,s.extra,s.total_asset FROM executerecord e
         JOIN business_asset_snapshot s ON s.asset_id=CASE WHEN ?2 THEN
           (SELECT asset_id FROM business_asset_snapshot WHERE input_id=e.input_id AND path='/before_account_assets')
           ELSE (SELECT asset_id FROM business_asset_binding WHERE record_id=e.id AND path='/account_assets') END
         WHERE e.id=?1 AND s.observation_valid=1 AND s.source='real' AND s.positions_kind='array'
         AND s.currency IS NOT NULL AND s.update_time_us IS NOT NULL AND s.extra IS NOT NULL
         AND s.input_id=e.input_id AND s.path=CASE WHEN ?2 THEN '/before_account_assets' ELSE '/after_account_assets' END")?;
    read_snapshot(c, &mut query, (record, before))
}

fn read_snapshot(
    c: &Connection,
    query: &mut rusqlite::Statement,
    params: impl rusqlite::Params,
) -> rusqlite::Result<Option<Snapshot>> {
    let Some((asset, currency, time, raw, equity)) = query
        .query_row(params, |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, Option<f64>>(4)?,
            ))
        })
        .optional()?
    else {
        return Ok(None);
    };
    let extra: Value = serde_json::from_str(&raw).unwrap_or_default();
    let Some(day) = text(&extra, "trading_day") else {
        return Ok(None);
    };
    let commission = number(&extra, "commission")
        .filter(|_| text(&extra, "commission_currency") == Some(&currency));
    let mut s = Snapshot {
        day: day.into(),
        currency,
        time,
        commission,
        equity,
        positions: BTreeMap::new(),
        complete: true,
    };
    let mut q = c.prepare_cached(
        "SELECT symbol,direction,extra FROM business_asset_position WHERE asset_id=?1",
    )?;
    let mut rows = q.query([asset])?;
    while let Some(r) = rows.next()? {
        let symbol = r.get::<_, Option<String>>(0)?.unwrap_or_default();
        let direction = r.get::<_, Option<String>>(1)?.unwrap_or_default();
        let p: Value = serde_json::from_str(&r.get::<_, Option<String>>(2)?.unwrap_or_default())
            .unwrap_or_default();
        let Some(native) = p
            .get("fee_rows")
            .unwrap_or(&p["native_positions"])
            .as_array()
            .filter(|v| !v.is_empty())
        else {
            s.complete = false;
            continue;
        };
        for v in native {
            s.add(&symbol, &direction, v, number(&p, "volume_multiple"));
        }
    }
    for row in extra["closed_position_fees"]
        .as_array()
        .into_iter()
        .flatten()
    {
        s.add(
            text(row, "symbol").unwrap_or_default(),
            text(row, "direction").unwrap_or_default(),
            row,
            number(row, "volume_multiple"),
        );
    }
    Ok(Some(s))
}

#[derive(Default)]
struct Leg {
    members: Vec<(i64, String)>,
    ids: Vec<String>,
    quantity: f64,
    turnover: f64,
    recorded: f64,
    settled: Vec<f64>,
}

#[derive(Serialize)]
pub(crate) struct Fee {
    pub fee_key: String,
    pub symbol: String,
    pub action: &'static str,
    pub currency: String,
    pub original: Option<f64>,
    pub corrected: Option<f64>,
    pub source: &'static str,
    pub count: usize,
    #[serde(skip)]
    pub members: Vec<(i64, String)>,
    #[serde(skip)]
    settled: Vec<f64>,
}

impl Fee {
    pub fn starts_after(&self, start: i64) -> bool {
        self.members
            .iter()
            .all(|(at, key)| *at > start && !key.starts_with("audit:"))
    }
    pub fn per_fill(&self) -> bool {
        self.source == "settlement" && self.corrected.is_none()
    }

    pub fn resolved(&self, record: i64) -> Option<GroupFee> {
        Some(GroupFee {
            id: format!("{record}:{}", self.fee_key),
            count: self.count,
            amount: self.corrected.or(self.original)?,
            currency: self.currency.clone(),
        })
    }
}

pub(crate) fn by_trade(
    c: &Connection,
    record: i64,
) -> rusqlite::Result<BTreeMap<String, GroupFee>> {
    trade_fees(c, record, None)
}

// Cost summaries count members in the selected set. Cumulative contributions
// release a whole group once, on its last fill, if it started after the baseline.
pub(crate) fn trade_fees(
    c: &Connection,
    record: i64,
    baseline: Option<i64>,
) -> rusqlite::Result<BTreeMap<String, GroupFee>> {
    let mut map = BTreeMap::new();
    for fee in resolve(c, record)? {
        if let Some(total) = fee.resolved(record) {
            let per_fill = fee.per_fill();
            if let Some(start) = baseline.filter(|_| !per_fill) {
                if fee.starts_after(start) {
                    if let Some((_, key)) = fee.members.last() {
                        map.insert(key.clone(), total);
                    }
                }
                continue;
            }
            for (index, (_, path)) in fee.members.into_iter().enumerate() {
                let group = if per_fill {
                    GroupFee {
                        id: format!("{}:{index}", total.id),
                        count: 1,
                        amount: fee.settled[index],
                        currency: total.currency.clone(),
                    }
                } else {
                    total.clone()
                };
                map.insert(path, group);
            }
        }
    }
    Ok(map)
}

fn close(a: f64, b: f64) -> bool {
    (a - b).abs() < 0.00001
}

// An absent starting position only qualifies when all opening and closing
// counters and turnover are explained by the new fills. A missing end row
// cannot establish a zero commission.
fn reconcile(
    before: &Snapshot,
    after: &Snapshot,
    key: &Position,
    opened: &Leg,
    closed: &Leg,
) -> (bool, Option<f64>) {
    let Some(b) = before
        .positions
        .get(key)
        .copied()
        .unwrap_or_else(|| before.complete.then(Totals::default))
    else {
        return (false, None);
    };
    let delta = opened.quantity - closed.quantity;
    let Some(a) = after.positions.get(key) else {
        return (
            after.complete && opened.quantity == 0.0 && close(b.volume + delta, 0.0),
            None,
        );
    };
    let Some(a) = a else { return (false, None) };
    let Some(mult) = a.multiplier.or(b.multiplier).filter(|m| *m > 0.0) else {
        return (false, None);
    };
    if !close(a.volume - b.volume, delta)
        || !close(a.opened - b.opened, opened.quantity)
        || !close(a.closed - b.closed, closed.quantity)
        || !close(a.open_amount - b.open_amount, opened.turnover * mult)
        || !close(a.close_amount - b.close_amount, closed.turnover * mult)
    {
        return (false, None);
    }
    let fee = a.fee - b.fee - opened.recorded - closed.recorded;
    if !fee.is_finite() || fee < 0.0 {
        return (false, None);
    }
    (true, Some(fee))
}

#[derive(Default)]
struct Execution {
    day: String,
    currency: Option<String>,
    legs: BTreeMap<(Position, bool), Leg>,
}

fn execution(c: &Connection, record: i64) -> rusqlite::Result<Option<Execution>> {
    let mut stmt = c.prepare_cached(
        "SELECT t.trade_key,t.symbol,t.trade_id,t.trade_volume,t.trade_price,t.extra,CASE WHEN t.fee IS NULL THEN 'absent' ELSE 'value' END,t.fee,t.fee_currency,e.account_id,coalesce(t.trade_time_us,e.created_at_us) AS at_us
         FROM account_trade t JOIN executerecord e ON t.account_id=e.account_id AND t.execution_id=e.execution_id
         WHERE e.id=?1 AND e.broker_type='ctp' AND e.result_staged=0 AND t.supplement IS NULL ORDER BY at_us,t.trade_key")?;
    let mut trades = stmt.query([record])?;
    let mut execution = Execution::default();
    let mut ids = BTreeSet::new();
    while let Some(row) = trades.next()? {
        let extra: Value =
            serde_json::from_str(&row.get::<_, Option<String>>(5)?.unwrap_or_default())
                .unwrap_or_default();
        let Some((key, opening, td)) = identity(
            &extra,
            row.get::<_, Option<String>>(1)?
                .as_deref()
                .unwrap_or_default(),
        ) else {
            return Ok(None);
        };
        let id = row.get::<_, Option<String>>(2)?.unwrap_or_default();
        if matches!(id.as_str(), "" | "null" | "\"\"")
            || !ids.insert((key.symbol.clone(), key.exchange.clone(), id.clone()))
            || !execution.day.is_empty() && execution.day != td
        {
            return Ok(None);
        }
        execution.day = td.into();
        let Some((qty, price)) = row
            .get::<_, Option<f64>>(3)?
            .zip(row.get::<_, Option<f64>>(4)?)
            .filter(|(q, p)| *q > 0.0 && *p > 0.0)
        else {
            return Ok(None);
        };
        let trade_id = serde_json::from_str::<String>(&id).unwrap_or_default();
        let trade_key = format!("{}:{td}:{}:{}", key.exchange, key.symbol, trade_id.trim());
        let group = execution.legs.entry((key, opening)).or_default();
        group.quantity += qty;
        group.turnover += qty * price;
        match row.get::<_, String>(6)?.as_str() {
            "value" => {
                let Some((fee, unit)) = row
                    .get::<_, Option<f64>>(7)?
                    .zip(row.get::<_, Option<String>>(8)?)
                else {
                    return Ok(None);
                };
                if execution.currency.as_ref().is_some_and(|u| u != &unit) {
                    return Ok(None);
                }
                execution.currency = Some(unit);
                group.recorded += fee;
            }
            "absent" | "null" => {
                if let Some(amount) =
                    crate::analysis::settlement::amount(c, row.get(9)?, &trade_key)?
                {
                    group.settled.push(amount);
                }
                group.members.push((row.get(10)?, row.get(0)?));
                group.ids.push(id);
            }
            _ => return Ok(None),
        }
    }
    Ok(Some(execution))
}

pub(crate) fn resolve(c: &Connection, record: i64) -> rusqlite::Result<Vec<Fee>> {
    let Some(Execution {
        day,
        currency: native_currency,
        legs,
    }) = execution(c, record)?
    else {
        return Ok(vec![]);
    };
    if legs.values().all(|leg| leg.members.is_empty()) {
        return Ok(vec![]);
    }
    let before = snapshot(c, record, true)?;
    let after = snapshot(c, record, false)?;
    let observed = after.as_ref().or(before.as_ref());
    let currency = observed.map_or("CNY", |s| s.currency.as_str());
    if currency.is_empty()
        || native_currency.as_ref().is_some_and(|u| u != currency)
        || before.as_ref().is_some_and(|s| s.currency != currency)
    {
        return Ok(vec![]);
    }
    let pair = before
        .as_ref()
        .zip(after.as_ref())
        .filter(|(b, a)| b.day == day && a.day == day && b.time < a.time);
    let mut saved = c.prepare_cached(
        "SELECT amount FROM account_manual_fee WHERE record_id=?1 AND fee_key=?2",
    )?;
    let mut result = Vec::new();
    let mut accounted = 0.0;
    let mut matched =
        pair.is_some_and(|(b, a)| b.complete && a.complete && unchanged_others(b, a, &legs));
    for ((key, open), mut leg) in legs {
        let (valid, inferred) = pair.map_or((false, None), |(b, a)| {
            let empty = Leg::default();
            let (opened, closed) = if open { (&leg, &empty) } else { (&empty, &leg) };
            reconcile(b, a, &key, opened, closed)
        });
        matched &= valid;
        accounted += leg.recorded;
        if leg.members.is_empty() {
            matched &= inferred.is_some_and(|v| close(v, 0.0));
            continue;
        }
        let action = match (key.long, open) {
            (true, true) => "开多",
            (true, false) => "平多",
            (false, true) => "开空",
            (false, false) => "平空",
        };
        // The same group is shipped with every fill. Keep its key bounded and
        // independent of the source order of trades.
        leg.ids.sort_unstable();
        let identity =
            serde_json::json!([day, key.exchange, key.symbol, key.hedge, action, leg.ids]);
        let fee_key = format!("{:x}", Sha256::digest(identity.to_string()));
        let corrected = saved
            .query_row((record, &fee_key), |r| r.get(0))
            .optional()?;
        let settled = currency == "CNY" && leg.settled.len() == leg.members.len();
        let original = if settled {
            let amount = leg.settled.iter().sum();
            matched &= inferred.is_none_or(|v| close(v, amount));
            Some(amount)
        } else {
            inferred
        };
        accounted += original.unwrap_or(0.0);
        if observed.is_none() && !settled {
            continue;
        }
        result.push(Fee {
            fee_key,
            symbol: key.symbol,
            action,
            currency: currency.to_owned(),

            original,
            corrected,
            source: if settled {
                "settlement"
            } else if inferred.is_some() {
                "position"
            } else {
                "missing"
            },
            count: leg.members.len(),
            members: leg.members,
            settled: leg.settled,
        });
    }
    // Only a single unexplained leg may receive the account delta. Manual
    // corrections never shift another position's inferred fee.
    if let Some((start, end)) = pair
        .filter(|_| matched)
        .and_then(|(b, a)| b.commission.zip(a.commission))
    {
        let mut missing = result.iter_mut().filter(|f| f.original.is_none());
        if let (Some(only), None) = (missing.next(), missing.next()) {
            let residual = end - start - accounted;
            if residual.is_finite() && residual >= 0.0 && end >= start {
                only.original = Some(residual);
                only.source = "account";
            }
        }
    }
    Ok(result)
}

fn identity<'a>(v: &'a Value, symbol: &str) -> Option<(Position, bool, &'a str)> {
    let opening = match text(v, "offset_flag")? {
        "0" => true,
        "1" | "3" | "4" => false,
        _ => return None,
    };
    let buy = match text(v, "direction")? {
        "0" => true,
        "1" => false,
        _ => return None,
    };
    Some((
        Position::new(symbol, v, buy == opening)?,
        opening,
        text(v, "trading_day")?,
    ))
}

fn unchanged_others(b: &Snapshot, a: &Snapshot, legs: &BTreeMap<(Position, bool), Leg>) -> bool {
    b.positions.keys().chain(a.positions.keys()).all(|k| {
        if legs.contains_key(&(k.clone(), true)) || legs.contains_key(&(k.clone(), false)) {
            return true;
        }
        let (Some(Some(x)), Some(Some(y))) = (b.positions.get(k), a.positions.get(k)) else {
            return false;
        };
        x.opened == y.opened
            && x.closed == y.closed
            && x.volume == y.volume
            && x.open_amount == y.open_amount
            && x.close_amount == y.close_amount
            && x.fee == y.fee
    })
}

// Include pre-execution reads and independent account refreshes, including flat positions.
fn adjacent(
    c: &Connection,
    account: i64,
    time: i64,
    before: bool,
) -> rusqlite::Result<Option<Snapshot>> {
    let order = if before {
        "< ?2 ORDER BY a.update_time_us DESC"
    } else {
        "> ?2 ORDER BY a.update_time_us ASC"
    };
    let mut stmt = c.prepare_cached(&format!("WITH assets(id) AS (
        SELECT asset_fact_id FROM account_asset_snapshot WHERE account_id=?1
        UNION SELECT b.asset_id FROM execution_input i JOIN business_asset_snapshot b ON b.input_id=i.id
        WHERE i.account_id=?1 AND b.path IN ('/before_account_assets','/after_account_assets'))
        SELECT a.asset_id,a.currency,a.update_time_us,a.extra,a.total_asset FROM assets JOIN business_asset_snapshot a ON a.asset_id=assets.id
        WHERE a.source='real' AND a.observation_valid=1 AND a.positions_kind='array'
        AND a.extra IS NOT NULL AND a.currency IS NOT NULL AND a.update_time_us {order} LIMIT 1"))?;
    read_snapshot(c, &mut stmt, (account, time))
}

#[derive(Default)]
struct ExternalLegs {
    opened: Leg,
    closed: Leg,
    count: i64,
    has_settlement: bool,
}

fn external_position(
    after: &Snapshot,
    t: &crate::analysis::external::Trade,
    opening: bool,
) -> Option<Position> {
    let long = (t.direction == "BUY") == opening;
    let mut keys = after.positions.keys().filter(|k| {
        k.symbol == t.symbol
            && k.exchange == t.exchange
            && k.long == long
            && t.hedge.as_ref().is_none_or(|h| h == &k.hedge)
    });
    let (Some(key), None) = (keys.next(), keys.next()) else {
        return None;
    };
    Some(key.clone())
}

// Opening balances can already include fills on their own trading day.
// Match a whole side, never guess which identical lots belong before the baseline.
pub(crate) fn exclude_baseline_fills(
    c: &Connection,
    state: &crate::analysis::State,
    trades: &mut Vec<crate::analysis::external::Trade>,
) -> rusqlite::Result<()> {
    let Some(at) = state.baseline_time else {
        return Ok(());
    };
    let mut query = c.prepare_cached(&format!("SELECT asset_id,currency,update_time_us,extra,total_asset
        FROM business_asset_snapshot WHERE source='real' AND observation_valid=1 AND positions_kind='array'
        AND update_time_us IS NOT NULL AND currency IS NOT NULL AND extra IS NOT NULL
        AND asset_id={}", crate::performance::observation_asset_id()))?;
    let Some(base) = read_snapshot(c, &mut query, (state.account_id, state.baseline_id, at))?
    else {
        return Ok(());
    };
    let mut groups = BTreeMap::<(Position, bool), Leg>::new();
    for t in trades.iter().filter(|t| {
        t.settlement_day.is_some() && t.key.split(':').nth(1) == Some(base.day.as_str())
    }) {
        let opening = t.offset == "0";
        let Some(key) = external_position(&base, t, opening) else {
            continue;
        };
        let leg = groups.entry((key, opening)).or_default();
        leg.quantity += t.volume;
        leg.turnover += t.volume * t.price * t.multiplier;
        leg.ids.push(t.key.clone());
    }
    let mut included = BTreeSet::new();
    let mut uncertain = BTreeSet::new();
    for ((key, opening), leg) in groups {
        let Some(totals) = base.positions[&key] else {
            uncertain.extend(leg.ids);
            continue;
        };
        let (volume, amount) = if opening {
            (totals.opened, totals.open_amount)
        } else {
            (totals.closed, totals.close_amount)
        };
        if !close(volume, leg.quantity) || !close(amount, leg.turnover) {
            if volume > 0. || amount > 0. {
                uncertain.extend(leg.ids);
            }
            continue;
        }
        // A timed fill can explain the same counters. Keep the statement in doubt in that case.
        let recorded = c
            .prepare_cached(
                "SELECT 1 FROM account_trade t JOIN executerecord e ON t.account_id=e.account_id AND t.execution_id=e.execution_id
          WHERE e.account_id=?1 AND e.result_staged=0 AND e.created_at_us<=?2 AND t.symbol=?3
          AND json_extract(t.extra,'$.trading_day')=?4 AND json_extract(t.extra,'$.direction')=?5
          AND (json_extract(t.extra,'$.offset_flag')='0')=?6
          UNION ALL SELECT 1 FROM account_trade WHERE account_id=?1 AND trade_time_us<=?2
          AND json_extract(supplement,'$.symbol')=?3 AND trade_key LIKE '%:'||?4||':%'
          AND json_extract(supplement,'$.settlement_day') IS NULL
          AND (json_extract(supplement,'$.direction')='BUY')=(?5='0')
          AND (json_extract(supplement,'$.offset')='0')=?6",
            )?
            .exists(rusqlite::params![
                state.account_id,
                at,
                key.symbol,
                base.day,
                if key.long == opening { "0" } else { "1" },
                opening
            ])?;
        if recorded {
            uncertain.extend(leg.ids);
        } else {
            included.extend(leg.ids);
        }
    }
    trades.retain_mut(|t| {
        t.baseline_uncertain = uncertain.contains(&t.key);
        !included.contains(&t.key)
    });
    Ok(())
}

// Multiple fills can share one observation interval. Only book the reconciled total.
pub(crate) fn external_fees(
    c: &Connection,
    account: i64,
    trades: &[crate::analysis::external::Trade],
) -> Result<BTreeMap<String, (f64, i64)>, crate::error::AnalysisError> {
    use crate::analysis::{failure, settlement, sql};
    let mut result = BTreeMap::new();
    let mut start = 0;
    while start < trades.len() {
        let t = &trades[start];
        let time = crate::time_us::parse(&t.time).map_err(|e| failure("ANALYSIS_FACTS", e))?;
        let before = adjacent(c, account, time, true).map_err(sql)?;
        let after = adjacent(c, account, time, false).map_err(sql)?;
        let mut groups = BTreeMap::<Position, ExternalLegs>::new();
        for trade in &trades[start..] {
            let ts =
                crate::time_us::parse(&trade.time).map_err(|e| failure("ANALYSIS_FACTS", e))?;
            if after.as_ref().is_some_and(|s| ts >= s.time) {
                break;
            }
            start += 1;
            let amount = settlement::amount(c, account, &trade.key).map_err(sql)?;
            if let Some(fee) = amount {
                let entry = result.entry(trade.symbol.clone()).or_insert((0.0, 0));
                entry.0 += fee;
                entry.1 += 1;
            }
            let (Some(b), Some(a)) = (&before, &after) else {
                continue;
            };
            if b.day != a.day
                || Some(b.day.as_str()) != trade.key.split(':').nth(1)
                || b.currency != "CNY"
                || a.currency != "CNY"
            {
                continue;
            }
            let opening = match trade.offset.as_str() {
                "0" => true,
                "1" | "3" | "4" => false,
                _ => continue,
            };
            let Some(key) = external_position(a, trade, opening) else {
                continue;
            };
            let group = groups.entry(key).or_default();
            let leg = if opening {
                &mut group.opened
            } else {
                &mut group.closed
            };
            leg.quantity += trade.volume;
            leg.turnover += trade.volume * trade.price;
            group.count += 1;
            group.has_settlement |= amount.is_some();
        }
        if let (Some(b), Some(a)) = (before, after) {
            for (key, group) in groups {
                if group.has_settlement {
                    continue;
                }
                if let (_, Some(fee)) = reconcile(&b, &a, &key, &group.opened, &group.closed) {
                    let entry = result.entry(key.symbol).or_insert((0.0, 0));
                    entry.0 += fee;
                    entry.1 += group.count;
                }
            }
        }
    }
    Ok(result)
}
