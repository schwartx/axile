//! Stream structured SQLite observations through independent range ledgers.
//!
//! Selection remains in SQLite, while only one observation, current holdings,
//! and daily output survive a scan. Historical JSON is never read here.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{Duration, NaiveDateTime};
use rusqlite::{Connection, OptionalExtension};
use serde::{Serialize, Serializer};
use serde_json::{json, Value};

use crate::replay::{Observation, ReplayClose, ReplayLedger};
use crate::result_reader::Point;

const ENGINE_VERSION: &str = "equity-ledger-1";

fn database_error(error: rusqlite::Error) -> String {
    error.to_string()
}

fn parse_time(value: i64) -> Result<NaiveDateTime, String> {
    crate::time_us::local_datetime(value)
}

fn canonical_time(value: NaiveDateTime) -> i64 {
    crate::calendar::timestamp_micros(value)
}

fn display_time(value: i64) -> Result<String, String> {
    crate::time_us::format(value)
}

fn serialize_time<S: Serializer>(value: &i64, serializer: S) -> Result<S::Ok, S::Error> {
    display_time(*value)
        .map_err(serde::ser::Error::custom)?
        .serialize(serializer)
}

fn serialize_optional_time<S: Serializer>(
    value: &Option<i64>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    value
        .map(display_time)
        .transpose()
        .map_err(serde::ser::Error::custom)?
        .serialize(serializer)
}

#[derive(Clone)]
struct Sample {
    time: i64,
    id: Option<i64>,
    execution_id: Option<String>,
    asset: Option<f64>,
}

impl Sample {
    fn from_observation(item: &Observation) -> Self {
        Self {
            time: item.time,
            id: Some(item.id),
            execution_id: item.execution_id.clone(),
            asset: item.asset,
        }
    }
}

#[derive(Clone)]
struct DaySamples {
    last: Sample,
    participant: Option<Sample>,
    closed: bool,
}

#[derive(Clone, Default, Serialize)]
pub(crate) struct Skips {
    pub(crate) count: usize,
    pub(crate) missing_target: usize,
    pub(crate) missing_ticks: usize,
    #[serde(serialize_with = "serialize_optional_time")]
    pub(crate) first_time: Option<i64>,
    #[serde(serialize_with = "serialize_optional_time")]
    pub(crate) last_time: Option<i64>,
}

/// Tracks the same carried target as build_wbt_input, without materializing bars.
#[derive(Clone)]
struct Participants {
    previous_symbols: BTreeSet<String>,
    used: usize,
    start: Option<i64>,
    skips: Skips,
    ledger: Option<ReplayLedger>,
}

impl Participants {
    fn capital(&self) -> Option<f64> {
        self.ledger
            .as_ref()
            .filter(|l| l.initialized)
            .map(|l| l.equity)
    }

    fn new(equity: Option<f64>, fee: f64, target_weight: bool) -> Result<Self, String> {
        Ok(Self {
            previous_symbols: BTreeSet::new(),
            used: 0,
            start: None,
            skips: Skips::default(),
            ledger: equity
                .map(|amount| ReplayLedger::new(amount, fee, target_weight))
                .transpose()?,
        })
    }

    fn push(&mut self, item: &Observation, target_weight: bool) -> Result<bool, String> {
        if item.carry_forward {
            if let Some(ledger) = self.ledger.as_mut() {
                if ledger.mark_held(item)? {
                    self.used += 1;
                    return Ok(true);
                }
            }
            return Ok(false);
        }
        let target = item.replay_target(target_weight);
        let missing = target.is_some_and(|t| {
            item.missing_symbols(t, self.previous_symbols.iter())
                .next()
                .is_some()
        });
        if target.is_none() || missing {
            self.skips.count += 1;
            if target.is_none() {
                self.skips.missing_target += 1;
            } else {
                self.skips.missing_ticks += 1;
            }
            self.skips.first_time.get_or_insert_with(|| item.time);
            self.skips.last_time = Some(item.time);
            if !item.quantity_target || target.is_none() {
                if missing {
                    if let Some(ledger) = self.ledger.as_mut() {
                        ledger.closes.insert(item.day()?, None);
                    }
                }
                return Ok(false);
            }
        }
        item.advance_symbols(
            target.expect("target checked above"),
            &mut self.previous_symbols,
        );
        if !missing {
            self.used += 1;
            self.start.get_or_insert(item.time);
        }
        if let Some(ledger) = self.ledger.as_mut() {
            ledger.push(item)?;
        }
        Ok(true)
    }
}

#[derive(Clone, Serialize)]
pub(crate) struct FallbackRange {
    #[serde(serialize_with = "serialize_time")]
    pub(crate) start: i64,
    #[serde(serialize_with = "serialize_time")]
    pub(crate) end: i64,
    pub(crate) count: usize,
}

#[derive(Serialize)]
pub(crate) struct Range {
    #[serde(flatten)]
    pub(crate) header: Value,
    pub(crate) points: Vec<Point>,
    pub(crate) sizing_fallback_ranges: Vec<FallbackRange>,
    pub(crate) skips: Option<Skips>,
    pub(crate) target_skips: Option<Skips>,
}

#[derive(Clone)]
struct RangeState {
    key: String,
    start: i64,
    count: usize,
    invalid_assets: usize,
    end: Option<i64>,
    baseline: Option<Sample>,
    days: BTreeMap<String, DaySamples>,
    executable: Participants,
    target: Participants,
    fallback_days: BTreeSet<String>,
    fallback_count: usize,
    fallback_ranges: Vec<FallbackRange>,
    in_fallback: bool,
}

struct RangeBaseline {
    key: &'static str,
    cutoff: i64,
    candidate: Option<(i64, f64)>,
    fallback_equity: Option<f64>,
}

fn baseline_eligible(item: &Observation) -> bool {
    !item.session_closed
        && item.asset.is_some_and(|asset| asset > 0.0)
        && item.replay_target(false).is_some_and(|target| {
            target.iter().all(|(symbol, weight)| {
                *weight == 0.0
                    || item.closed_symbols.contains(symbol)
                    || item.quantity_target
                    || item.prices.contains_key(symbol)
            })
        })
}

impl RangeBaseline {
    fn push(&mut self, item: &Observation) {
        let Some(asset) = item.asset.filter(|asset| *asset > 0.0) else {
            return;
        };
        if item.time >= self.cutoff && self.fallback_equity.is_none() {
            self.fallback_equity = Some(asset);
        }
        // A partial-session observation cannot replace an anchor with an existing position.
        if baseline_eligible(item)
            && (self.candidate.is_none()
                || item.time <= self.cutoff && item.closed_symbols.is_empty())
        {
            self.candidate = Some((item.time, asset));
        }
    }
}

pub(crate) const MANUAL_ASSETS: &str = "FROM account_asset_snapshot s
    JOIN business_asset_snapshot a ON a.asset_id=s.asset_fact_id AND a.account_snapshot_id=s.id
    WHERE s.account_id=?1 AND s.source='manual' AND a.source='real'
      AND a.observation_valid=1 AND a.total_asset IS NOT NULL";

pub(crate) fn bounds(c: &Connection, account: i64) -> rusqlite::Result<(Option<i64>, Option<i64>)> {
    c.query_row(
        &format!(
            "SELECT min(first),max(last) FROM (
        -- Separate index seeks. SQLite scans the entire account for a combined min/max.
        SELECT (SELECT created_at_us FROM executerecord WHERE account_id=?1 AND result_staged=0
                ORDER BY created_at_us LIMIT 1) AS first,
               (SELECT created_at_us FROM executerecord WHERE account_id=?1 AND result_staged=0
                ORDER BY created_at_us DESC LIMIT 1) AS last
        UNION ALL SELECT min(s.created_at_us),max(s.created_at_us) {MANUAL_ASSETS}
        UNION ALL SELECT min(cutoff_us),max(cutoff_us) FROM account_settlement_equity WHERE account_id=?1)"
        ),
        [account],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
}

// Live-only events are streamed alongside executions. Ties are processed as
// execution, manual, settlement, without sending an equity event to replay.
#[derive(Clone, Copy)]
struct EquityEvent {
    day: Option<chrono::NaiveDate>,
    time: i64,
    asset: f64,
    settlement: bool,
}

fn equity_statement(c: &Connection) -> rusqlite::Result<rusqlite::Statement<'_>> {
    c.prepare(&format!(
        "SELECT s.created_at_us,a.total_asset,0,s.id,cast(json_extract(a.extra,'$.trading_day') as text) {MANUAL_ASSETS}
         AND s.created_at_us>?2 AND s.created_at_us<=?3
         UNION ALL
         SELECT cutoff_us,equity,1,0,NULL FROM account_settlement_equity
         WHERE account_id=?1 AND cutoff_us>?2 AND cutoff_us<=?3
         ORDER BY 1,3,4"
    ))
}

struct EquityEvents<'a> {
    connection: &'a Connection,
    channel: String,
    rows: rusqlite::Rows<'a>,
    next: Option<EquityEvent>,
}

impl<'a> EquityEvents<'a> {
    fn new(
        connection: &'a Connection,
        stmt: &'a mut rusqlite::Statement<'_>,
        account: i64,
        after: i64,
        until: i64,
    ) -> rusqlite::Result<Self> {
        Ok(Self {
            connection,
            channel: connection
                .query_row(
                    "SELECT trade_channel FROM account WHERE id=?1",
                    [account],
                    |r| r.get(0),
                )
                .optional()?
                .unwrap_or_default(),
            rows: stmt.query([account, after, until])?,
            next: None,
        })
    }

    fn before(&mut self, limit: Option<i64>) -> rusqlite::Result<Option<EquityEvent>> {
        if self.next.is_none() {
            let Some(row) = self.rows.next()? else {
                return Ok(None);
            };
            let time = row.get(0)?;
            self.next = Some(EquityEvent {
                time,
                day: crate::calendar::trading_day(
                    self.connection,
                    &self.channel,
                    time,
                    row.get::<_, Option<String>>(4)?.as_deref(),
                )?,
                asset: row.get(1)?,
                settlement: row.get(2)?,
            });
        }
        Ok(self
            .next
            .take_if(|event| limit.is_none_or(|t| event.time < t)))
    }
}

impl RangeState {
    fn push_equity(&mut self, event: EquityEvent) -> Result<(), String> {
        let EquityEvent {
            day,
            time,
            asset,
            settlement,
        } = event;
        if time < self.start {
            return Ok(());
        }
        let same_time = self.end == Some(time);
        self.end = Some(time);
        let sample = Sample {
            time,
            asset: Some(asset),
            id: None,
            execution_id: None,
        };
        if self.baseline.is_none() {
            // Only keep an open day if finish() can emit its row.
            if asset <= 0.0 {
                return Ok(());
            }
            self.baseline = Some(sample.clone());
        } else if settlement
            && self.baseline.as_ref().is_some_and(|b| b.time == time)
            && asset > 0.0
        {
            self.baseline.as_mut().unwrap().asset = Some(asset);
        }
        let day = day.unwrap_or(parse_time(time)?.date()).to_string();
        if !same_time {
            self.count += 1;
        }
        let Some(samples) = self.days.get_mut(&day) else {
            self.days.insert(
                day,
                DaySamples {
                    last: sample,
                    participant: None,
                    closed: true,
                },
            );
            return Ok(());
        };
        let close = samples.participant.as_ref().unwrap_or(&samples.last);
        if settlement {
            // Keep the real position and fill cutoff. Persist the corrected
            // close separately from the raw last execution for hydration.
            let mut corrected = close.clone();
            corrected.asset = Some(asset);
            samples.participant = Some(corrected);
        } else if time > close.time || (time == close.time && close.asset.is_none()) {
            if samples.last.id.is_none() {
                samples.last = sample.clone();
            }
            samples.participant = Some(sample);
        }
        Ok(())
    }

    // A closed session can settle an existing day once, never create a new day.
    fn close_session(&mut self, day: &str, item: &Observation) -> Result<(), String> {
        let Some(samples) = self.days.get_mut(day) else {
            return Ok(());
        };
        if samples.closed || item.asset.is_none() {
            return Ok(());
        }
        for ledger in [&mut self.executable.ledger, &mut self.target.ledger]
            .into_iter()
            .flatten()
        {
            ledger.mark_held(item)?;
        }
        samples.last = Sample::from_observation(item);
        samples.participant = Some(samples.last.clone());
        samples.closed = true;
        Ok(())
    }

    fn push(&mut self, item: &Observation, fee: f64, include_backtest: bool) -> Result<(), String> {
        if item.time < self.start {
            return Ok(());
        }
        self.count += 1;
        self.invalid_assets += usize::from(item.asset.is_none());
        self.end = Some(item.time);
        // Live equity may already be known from a manual refresh or settlement.
        // Start trading only with capital observed at an open execution.
        if include_backtest && self.executable.ledger.is_none() {
            if item.session_closed || !item.asset.is_some_and(|v| v > 0.0) {
                return Ok(());
            }
            self.executable = Participants::new(item.asset, fee, false)?;
            self.target = Participants::new(item.asset, fee, true)?;
        }
        let day = item.day()?;
        if item.session_closed {
            return self.close_session(&day, item);
        }
        if self.baseline.is_none() && item.asset.is_some_and(|asset| asset > 0.0) {
            self.baseline = Some(Sample::from_observation(item));
        }
        let participant = self.executable.push(item, false)?;
        if include_backtest {
            self.target.push(item, true)?;
            if participant && item.sizing_fallback {
                self.fallback_count += 1;
                self.fallback_days.insert(day.clone());
                if self.in_fallback {
                    let current = self
                        .fallback_ranges
                        .last_mut()
                        .expect("open fallback range");
                    current.end = item.time;
                    current.count += 1;
                } else {
                    self.fallback_ranges.push(FallbackRange {
                        start: item.time,
                        end: item.time,
                        count: 1,
                    });
                }
                self.in_fallback = true;
            } else if participant {
                // Skipped observations do not split participating fallback ranges.
                self.in_fallback = false;
            }
        }
        if self.baseline.is_some() {
            let sample = Sample::from_observation(item);
            let samples = self.days.entry(day).or_insert_with(|| DaySamples {
                last: sample.clone(),
                participant: None,
                closed: false,
            });
            samples.closed = false;
            samples.last = sample.clone();
            if participant {
                samples.participant = Some(sample);
            }
        }
        Ok(())
    }

    fn finish(
        self,
        settings: &Value,
        record_count: i64,
        include_backtest: bool,
        previous: Option<&Point>,
    ) -> Result<Range, String> {
        let executable_start = self.executable.start;
        let target_start = self.target.start;
        let executable_daily = self.executable.ledger.map(ReplayLedger::finish);
        let target_daily = self.target.ledger.map(ReplayLedger::finish);
        let points = merge_daily(
            self.baseline.as_ref(),
            &self.days,
            executable_daily.as_ref(),
            executable_start,
            target_daily.as_ref(),
            target_start,
            &self.fallback_days,
            previous,
        )?;
        let baseline = points
            .first()
            .map(|point| display_time(point.observed_at))
            .transpose()?;
        let header = json!({
            "settings": settings,
            "backtest_included": include_backtest,
            "engine_version": ENGINE_VERSION,
            "range": self.key,
            "baseline": baseline,
            "end": self.end.map(display_time).transpose()?,
            "record_count": record_count,
            "observation_count": self.count,
            "used_record_count": if include_backtest { self.executable.used } else { 0 },
            "target_used_record_count": if include_backtest { self.target.used } else { 0 },
            "invalid_asset_count": self.invalid_assets,
            "sizing_fallback_count": if include_backtest && self.count > 0 { Some(self.fallback_count) } else { None },
            "bindings": [],
            "executions": [],
            "calendar": {"status":"unavailable", "calendar_id":null, "label":null,
                "closed_ranges":[], "unavailable_ranges":[]}
        });
        Ok(Range {
            header,
            points,
            sizing_fallback_ranges: self.fallback_ranges,
            skips: (include_backtest && self.count > 0).then_some(self.executable.skips),
            target_skips: (include_backtest && self.count > 0).then_some(self.target.skips),
        })
    }
}

fn replay_close(
    daily: Option<&BTreeMap<String, ReplayClose>>,
    day: &str,
    observed_at: i64,
    start: Option<i64>,
    previous: Option<f64>,
) -> Result<Option<ReplayClose>, String> {
    let (Some(daily), Some(start)) = (daily, start) else {
        return Ok(None);
    };
    if observed_at < start {
        return Ok(None);
    }
    Ok(Some(*daily.get(day).unwrap_or(&ReplayClose {
        cumulative_return: previous,
        daily_return: previous.map(|_| 0.0),
    })))
}

#[allow(clippy::too_many_arguments)]
fn merge_daily(
    baseline: Option<&Sample>,
    days: &BTreeMap<String, DaySamples>,
    daily: Option<&BTreeMap<String, ReplayClose>>,
    start: Option<i64>,
    target_daily: Option<&BTreeMap<String, ReplayClose>>,
    target_start: Option<i64>,
    fallback_days: &BTreeSet<String>,
    previous: Option<&Point>,
) -> Result<Vec<Point>, String> {
    let Some(base) = baseline else {
        return Ok(Vec::new());
    };
    let base_asset = base.asset.expect("positive baseline");
    let from_backtest = daily.is_some() && start.is_some_and(|when| when <= base.time);
    let from_target = target_daily.is_some() && target_start.is_some_and(|when| when <= base.time);
    let mut points = vec![Point {
        date: parse_time(base.time)?
            .format("%Y-%m-%dT%H:%M:%S%.6f")
            .to_string(),
        observed_at: base.time,
        record_id: base.id,
        execution_id: base.execution_id.clone(),
        account_return: Some(0.0),
        account_equity: Some(base_asset),
        portfolio_return: from_backtest.then_some(0.0),
        account_daily_return: None,
        portfolio_daily_return: None,
        target_portfolio_return: from_target.then_some(0.0),
        target_portfolio_daily_return: None,
        sizing_fallback: false,
        difference: from_backtest.then_some(0.0),
    }];
    let mut previous_asset = previous.map_or(Some(base_asset), |p| p.account_equity);
    let (mut portfolio, mut target_portfolio) = previous.map_or((Some(0.0), Some(0.0)), |p| {
        (p.portfolio_return, p.target_portfolio_return)
    });
    for (day, samples) in days {
        let last = samples.participant.as_ref().unwrap_or(&samples.last);
        let account = last.asset.map(|amount| amount / base_asset - 1.0);
        let account_daily = last.asset.and_then(|amount| {
            previous_asset
                .filter(|previous| *previous > 0.0)
                .map(|previous| amount / previous - 1.0)
        });
        previous_asset = last.asset;
        let close = replay_close(daily, day, last.time, start, portfolio)?;
        let target_close =
            replay_close(target_daily, day, last.time, target_start, target_portfolio)?;
        if let Some(close) = close {
            portfolio = close.cumulative_return;
        }
        if let Some(close) = target_close {
            target_portfolio = close.cumulative_return;
        }
        points.push(Point {
            date: day.clone(),
            observed_at: last.time,
            record_id: last.id,
            execution_id: last.execution_id.clone(),
            account_return: account,
            account_equity: last.asset,
            portfolio_return: close.and_then(|value| value.cumulative_return),
            account_daily_return: account_daily,
            portfolio_daily_return: close.and_then(|value| value.daily_return),
            target_portfolio_return: target_close.and_then(|value| value.cumulative_return),
            target_portfolio_daily_return: target_close.and_then(|value| value.daily_return),
            sizing_fallback: fallback_days.contains(day),
            difference: account.and_then(|account| {
                close.and_then(|value| value.cumulative_return.map(|r| account - r))
            }),
        });
    }
    Ok(points)
}

/// Group a joined cursor into one owned observation, releasing it after use.
fn scan(
    connection: &Connection,
    account_id: i64,
    start: i64,
    mut consume: impl FnMut(&Observation) -> Result<(), String>,
) -> Result<(), String> {
    crate::fact_observation::scan(connection, account_id, start, |item| consume(&item))
}

fn check_source_version(
    connection: &Connection,
    account_id: i64,
    expected: SourceVersionCheck,
) -> Result<(), String> {
    let SourceVersionCheck::Version(expected) = expected else {
        return Ok(());
    };
    let actual: Option<i64> = connection
        .query_row(
            "SELECT source_version FROM account_analysis WHERE account_id=?1",
            [account_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(database_error)?;
    if actual != expected {
        return Err(
            "SOURCE_VERSION_CHANGED: analysis source changed before the read snapshot".to_owned(),
        );
    }
    Ok(())
}

/// Verify the replay snapshot is complete without reading raw JSON payloads.
fn check_observation_facts(connection: &Connection, account_id: i64) -> Result<(), String> {
    crate::fact_integrity::validate(connection, account_id)
}

/// 读路径性能计算的领域入参:账户、可选区间与回测语义。
pub struct PerformanceRequest {
    pub account_id: i64,
    pub range: Option<&'static str>,
    pub include_backtest: bool,
    pub include_metadata: bool,
    pub require_observation_facts: bool,
    pub expected_source_version: SourceVersionCheck,
    pub backtest_fee_rate: f64,
}

/// 源版本守卫的三态:跳过、要求行不存在、要求版本相等。
#[derive(Clone, Copy)]
pub enum SourceVersionCheck {
    Skip,
    Version(Option<i64>),
}

pub fn performance(connection: &Connection, request: &PerformanceRequest) -> Result<Value, String> {
    let mut ranges = calculate(connection, request)?;
    if request.range.is_some() {
        return serde_json::to_value(ranges.pop()).map_err(|error| error.to_string());
    }
    ranges
        .into_iter()
        .map(|range| {
            Ok((
                range.header["range"]
                    .as_str()
                    .expect("calculated range")
                    .to_owned(),
                serde_json::to_value(range).map_err(|error| error.to_string())?,
            ))
        })
        .collect::<Result<serde_json::Map<_, _>, String>>()
        .map(Value::Object)
}

pub(crate) fn calculate(
    connection: &Connection,
    request: &PerformanceRequest,
) -> Result<Vec<Range>, String> {
    let (states, settings, count) = calculate_states(connection, request)?;
    states
        .into_iter()
        .map(|state| {
            let mut range = state.finish(&settings, count, request.include_backtest, None)?;
            let mut points = serde_json::to_value(&range.points).map_err(|e| e.to_string())?;
            let adjustment = crate::cash_flows::adjust(
                connection,
                request.account_id,
                points.as_array_mut().unwrap(),
            )
            .map_err(|e| e.to_string())?;
            for (point, value) in range.points.iter_mut().zip(points.as_array().unwrap()) {
                point.account_return = value["account_return"].as_f64();
                point.account_daily_return = value["account_daily_return"].as_f64();
                point.difference = value["difference"].as_f64();
            }
            range.header["cash_flow_adjustment"] = adjustment;
            if request.include_metadata {
                crate::calendar::enrich(connection, request.account_id, &mut range.header)?;
            }
            Ok(range)
        })
        .collect()
}
fn calculate_states(
    connection: &Connection,
    request: &PerformanceRequest,
) -> Result<(Vec<RangeState>, Value, i64), String> {
    let account_id = request.account_id;
    check_source_version(connection, account_id, request.expected_source_version)?;
    if request.require_observation_facts {
        check_observation_facts(connection, account_id)?;
    }
    let fee = request.backtest_fee_rate;
    if !fee.is_finite() || !(0.0..1.0).contains(&fee) {
        return Err("backtest_fee_rate must be finite and in [0,1)".to_owned());
    }
    let settings = json!({"backtest_weight_type":"cs", "backtest_fee_rate":fee});
    let include_backtest = request.include_backtest;
    let record_count: i64 = connection
        .query_row(
            "SELECT count(*) FROM executerecord WHERE account_id=?1 AND result_staged=0",
            [account_id],
            |row| row.get(0),
        )
        .map_err(database_error)?;
    let (first, last) = bounds(connection, account_id).map_err(database_error)?;
    let range_keys: &[&str] = match request.range {
        None => &["30", "90", "all"],
        Some("30") => &["30"],
        Some("90") => &["90"],
        Some("all") => &["all"],
        Some(_) => return Err("range must be 30, 90 or all".to_owned()),
    };
    let mut baselines = Vec::new();
    for &key in range_keys {
        let cutoff = if let (Some(first), Some(last)) = (&first, &last) {
            if key == "all" {
                *first
            } else {
                canonical_time(
                    parse_time(*last)? - Duration::days(key.parse::<i64>().expect("range days")),
                )
            }
        } else {
            0
        };
        baselines.push(RangeBaseline {
            key,
            cutoff,
            candidate: None,
            fallback_equity: None,
        });
    }
    crate::fact_observation::scan(connection, account_id, i64::MIN, |item| {
        for baseline in &mut baselines {
            baseline.push(&item);
        }
        Ok(())
    })?;
    let mut states = Vec::new();
    for baseline in baselines {
        let (start, initial_equity) = match (baseline.key, baseline.candidate) {
            ("all", _) => (baseline.cutoff, None),
            (_, Some((time, asset))) => (time, Some(asset)),
            (_, None) => (baseline.cutoff, baseline.fallback_equity),
        };
        let executable = Participants::new(
            if include_backtest {
                initial_equity
            } else {
                None
            },
            fee,
            false,
        )?;
        let target = Participants::new(
            if include_backtest {
                initial_equity
            } else {
                None
            },
            fee,
            true,
        )?;
        states.push(RangeState {
            key: baseline.key.into(),
            start,
            count: 0,
            invalid_assets: 0,
            end: None,
            baseline: None,
            days: BTreeMap::new(),
            executable,
            target,
            fallback_days: BTreeSet::new(),
            fallback_count: 0,
            fallback_ranges: Vec::new(),
            in_fallback: false,
        });
    }
    if let Some(start) = states.iter().map(|state| state.start).min() {
        let mut stmt = equity_statement(connection).map_err(database_error)?;
        let mut events = EquityEvents::new(
            connection,
            &mut stmt,
            account_id,
            start.saturating_sub(1),
            i64::MAX,
        )
        .map_err(database_error)?;
        scan(connection, account_id, start, |item| {
            while let Some(event) = events.before(Some(item.time)).map_err(database_error)? {
                for state in &mut states {
                    state.push_equity(event)?;
                }
            }
            for state in &mut states {
                state.push(item, fee, include_backtest)?;
            }
            Ok(())
        })?;
        while let Some(event) = events.before(None).map_err(database_error)? {
            for state in &mut states {
                state.push_equity(event)?;
            }
        }
    }
    Ok((states, settings, record_count))
}

pub(crate) mod incremental;
pub(crate) mod preview;
