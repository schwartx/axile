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

use crate::replay::ENGINE_VERSION;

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
    fn matches_day(&self, c: &Connection, account: i64, day: &str) -> Result<bool, String> {
        let mut stmt = c
            .prepare_cached(&format!(
                "SELECT CAST(json_extract(extra,'$.trading_day') AS TEXT)
                 FROM business_asset_snapshot WHERE asset_id={}",
                observation_asset_id()
            ))
            .map_err(database_error)?;
        let trading_day: Option<String> = stmt
            .query_row(rusqlite::params![account, self.id, self.time], |r| r.get(0))
            .optional()
            .map_err(database_error)?
            .flatten();
        Ok(trading_day
            .filter(|v| !v.is_empty())
            .is_none_or(|value| value.replace('-', "") == day.replace('-', "")))
    }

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

/// Participation follows the positions actually advanced by the ledger.
#[derive(Clone)]
struct Participants {
    used: usize,
    start: Option<i64>,
    skips: Skips,
    ledger: Option<ReplayLedger>,
}

impl Participants {
    fn new(equity: Option<f64>, fee: f64, target_weight: bool) -> Result<Self, String> {
        Ok(Self {
            used: 0,
            start: None,
            skips: Skips::default(),
            ledger: equity
                .map(|amount| ReplayLedger::new(amount, fee, target_weight))
                .transpose()?,
        })
    }

    fn push(&mut self, item: &Observation) -> Result<bool, String> {
        let Some(ledger) = self.ledger.as_mut() else {
            return Ok(false);
        };
        let gaps = ledger.push(item)?;
        if !gaps.complete() {
            self.skips.count += 1;
            self.skips.missing_target += usize::from(gaps.target);
            self.skips.missing_ticks +=
                usize::from(!gaps.marks.is_empty() || !gaps.trades.is_empty());
            self.skips.first_time.get_or_insert(item.time);
            self.skips.last_time = Some(item.time);
        } else if ledger.initialized {
            self.used += 1;
            self.start.get_or_insert(item.time);
        }
        Ok(ledger.initialized && !gaps.target)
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

fn execution_equity_eligible(item: &Observation) -> bool {
    !item.session_closed && item.asset.is_some_and(|asset| asset > 0.0)
}

fn baseline_eligible(item: &Observation) -> bool {
    execution_equity_eligible(item) && item.replay_target(false).is_some()
}

// Start even with a partial first instruction, so priced positions are not
// lost. A later partial observation cannot replace an existing range anchor.
fn can_reanchor(item: &Observation) -> bool {
    item.closed_symbols.is_empty()
        && item.replay_target(false).is_some_and(|target| {
            target
                .iter()
                .all(|(symbol, value)| *value == 0.0 || item.prices.contains_key(symbol))
        })
}

pub(crate) fn rolling_cutoff(last: i64, range: &str) -> Result<i64, String> {
    let days = range.parse::<i64>().map_err(|e| e.to_string())?;
    Ok(canonical_time(parse_time(last)? - Duration::days(days)))
}

impl RangeBaseline {
    fn push(&mut self, item: &Observation) {
        let Some(asset) = item.asset.filter(|asset| *asset > 0.0) else {
            return;
        };
        if item.time >= self.cutoff && self.fallback_equity.is_none() {
            self.fallback_equity = Some(asset);
        }
        if baseline_eligible(item)
            && (self.candidate.is_none() || item.time <= self.cutoff && can_reanchor(item))
        {
            self.candidate = Some((item.time, asset));
        }
    }
}

pub(crate) const MANUAL_ASSETS: &str = "FROM account_asset_snapshot s
    JOIN business_asset_snapshot a ON a.asset_id=s.asset_fact_id AND a.account_snapshot_id=s.id
    WHERE s.account_id=?1 AND s.source='manual' AND a.source='real'
      AND a.observation_valid=1 AND a.total_asset IS NOT NULL";

// 同一观测的交易日、持仓和累计成交必须来自同一份资产快照。
// 参数按账户、执行记录（可空）、观测时刻绑定。
pub(crate) fn observation_asset_id() -> String {
    format!(
        "CASE WHEN ?2 IS NOT NULL THEN (
        SELECT asset_id FROM business_asset_binding WHERE record_id=?2 AND path='/account_assets'
    ) ELSE (
        SELECT s.asset_fact_id {MANUAL_ASSETS} AND s.created_at_us=?3 ORDER BY s.id DESC LIMIT 1
    ) END"
    )
}

pub(crate) fn bounds(c: &Connection, account: i64) -> rusqlite::Result<(Option<i64>, Option<i64>)> {
    c.query_row(
        &format!(
            "SELECT min(first),max(last) FROM (
        SELECT min(created_at_us) AS first,max(created_at_us) AS last FROM executerecord
        WHERE account_id=?1 AND result_staged=0
        UNION ALL SELECT min(s.created_at_us),max(s.created_at_us) {MANUAL_ASSETS}
        UNION ALL SELECT min(cutoff_us),max(cutoff_us) FROM account_settlement_equity WHERE account_id=?1)"
        ),
        [account],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
}

impl RangeState {
    fn new(
        key: &str,
        start: i64,
        initial_equity: Option<f64>,
        fee: f64,
        include_backtest: bool,
    ) -> Result<Self, String> {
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
        Ok(RangeState {
            key: key.into(),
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
        })
    }

    // Merge equity after replay so an asset refresh cannot place a theoretical trade.
    fn merge_assets(
        &mut self,
        c: &Connection,
        account: i64,
        after: i64,
        until: i64,
    ) -> Result<(), String> {
        let mut stmt = c
            .prepare(&format!(
                "SELECT s.created_at_us,a.total_asset {MANUAL_ASSETS}
            AND s.created_at_us>=?2 AND s.created_at_us>?3 AND s.created_at_us<=?4 ORDER BY s.created_at_us,s.id"
            ))
            .map_err(database_error)?;
        let futures = crate::calendar::futures_account(c, account).map_err(database_error)?;
        let start = self.baseline.as_ref().map_or(self.start, |b| b.time);
        let rows = stmt
            .query_map(rusqlite::params![account, start, after, until], |row| {
                Ok(Sample {
                    id: None,
                    execution_id: None,
                    time: row.get(0)?,
                    asset: row.get(1)?,
                })
            })
            .map_err(database_error)?;
        for row in rows {
            let sample = row.map_err(database_error)?;
            if self.baseline.is_none() {
                if !sample.asset.is_some_and(|v| v > 0.0) {
                    continue;
                }
                self.baseline = Some(sample.clone());
            }
            self.end = Some(self.end.map_or(sample.time, |end| end.max(sample.time)));
            self.count += 1;
            let day = crate::calendar::performance_day(sample.time, futures)?.to_string();
            let samples = self.days.entry(day).or_insert_with(|| DaySamples {
                last: sample.clone(),
                participant: None,
                closed: true,
            });
            if sample.time > samples.participant.as_ref().unwrap_or(&samples.last).time {
                samples.participant = Some(sample.clone());
                if samples.last.id.is_none() {
                    samples.last = sample;
                }
            }
        }
        self.merge_settlements(c, account, start, after, until)
    }

    fn merge_settlements(
        &mut self,
        c: &Connection,
        account: i64,
        start: i64,
        after: i64,
        until: i64,
    ) -> Result<(), String> {
        let mut stmt = c
            .prepare(
                "SELECT day,cutoff_us,equity FROM account_settlement_equity
            WHERE account_id=?1 AND cutoff_us>=?2 AND day>=?3 AND cutoff_us<=?4 ORDER BY day",
            )
            .map_err(database_error)?;
        let first = if after == i64::MIN {
            String::new()
        } else {
            parse_time(after)?.date().to_string()
        };
        let mut rows = stmt
            .query(rusqlite::params![account, start, first, until])
            .map_err(database_error)?;
        while let Some(row) = rows.next().map_err(database_error)? {
            let day: String = row.get(0).map_err(database_error)?;
            let time: i64 = row.get(1).map_err(database_error)?;
            let equity: f64 = row.get(2).map_err(database_error)?;
            let close = Sample {
                time,
                asset: Some(equity),
                id: None,
                execution_id: None,
            };
            // 结算单可早于首次手动刷新，只提供权益，不推造持仓或回测执行。
            // 查询起点已受执行基准约束，不能把回测起点向前移动。
            if self.baseline.as_ref().is_none_or(|b| time < b.time) {
                if equity <= 0. {
                    continue;
                }
                self.baseline = Some(close.clone());
            }
            self.end = Some(self.end.map_or(time, |end| end.max(time)));
            if let Some(samples) = self.days.get_mut(&day) {
                let sample = samples.participant.as_mut().unwrap_or(&mut samples.last);
                // 同一自然日的夜盘属于下个交易日，不能把日盘权益拼到夜盘持仓上。
                if sample.time <= time && sample.matches_day(c, account, &day)? {
                    sample.asset = close.asset;
                }
            } else {
                self.count += 1;
                self.days.insert(
                    day,
                    DaySamples {
                        last: close,
                        participant: None,
                        closed: true,
                    },
                );
            }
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

    fn push(
        &mut self,
        item: &Observation,
        time: i64,
        include_backtest: bool,
    ) -> Result<(), String> {
        if time < self.start {
            return Ok(());
        }
        self.count += 1;
        self.invalid_assets += usize::from(item.asset.is_none());
        self.end = Some(item.time);
        let day = item.day()?;
        if item.session_closed {
            return self.close_session(&day, item);
        }
        if self.baseline.is_none() && execution_equity_eligible(item) {
            self.baseline = Some(Sample::from_observation(item));
        }
        let participant = self.executable.push(item)?;
        if include_backtest {
            self.target.push(item)?;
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
            // An incomplete replay must not hide a later account observation.
            samples.participant = Some(sample);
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
    start: Option<i64>,
    previous: Option<f64>,
) -> Result<Option<ReplayClose>, String> {
    let (Some(daily), Some(start)) = (daily, start) else {
        return Ok(None);
    };
    if day < parse_time(start)?.date().to_string().as_str() {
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
        let close = replay_close(daily, day, start, portfolio)?;
        let target_close = replay_close(target_daily, day, target_start, target_portfolio)?;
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
    pub metadata_markets: Option<Value>,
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
            if let Some(markets) = &request.metadata_markets {
                crate::calendar::enrich(
                    connection,
                    request.account_id,
                    markets,
                    &mut range.header,
                )?;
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
                rolling_cutoff(*last, key)?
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
        let (start, initial_equity) = match baseline.candidate {
            Some((time, asset)) => (time, Some(asset)),
            None => (baseline.cutoff, baseline.fallback_equity),
        };
        states.push(RangeState::new(
            baseline.key,
            start,
            initial_equity,
            fee,
            include_backtest,
        )?);
    }
    if let Some(start) = states.iter().map(|state| state.start).min() {
        scan(connection, account_id, start, |item| {
            let time = item.time;
            for state in &mut states {
                state.push(item, time, include_backtest)?;
            }
            Ok(())
        })?;
    }
    for state in &mut states {
        state.merge_assets(connection, account_id, i64::MIN, i64::MAX)?;
    }
    Ok((states, settings, record_count))
}

pub(crate) mod incremental;
