//! Incremental account replay. Keep the current ledgers and derive daily closes
//! for the staged analysis batch. Rolling charts use the stored daily series.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{Duration, NaiveDateTime};
use rusqlite::{Connection, OptionalExtension};

use crate::replay::{Observation, ReplayClose, ReplayLedger};
use crate::result_reader::Point;

fn database_error(error: rusqlite::Error) -> String {
    error.to_string()
}

fn parse_time(value: i64) -> Result<NaiveDateTime, String> {
    crate::time_us::local_datetime(value)
}

fn canonical_time(value: NaiveDateTime) -> i64 {
    crate::calendar::timestamp_micros(value)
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

struct DaySamples {
    last: Sample,
    participant: Option<Sample>,
    closed: bool,
}

#[derive(Default)]
struct Skips {
    count: usize,
    missing_target: usize,
    missing_ticks: usize,
    first_time: Option<i64>,
    last_time: Option<i64>,
}

/// Participation follows the positions actually advanced by the ledger.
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

struct RangeState {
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
}

fn execution_equity_eligible(item: &Observation) -> bool {
    !item.session_closed && item.asset.is_some_and(|asset| asset > 0.0)
}

fn baseline_eligible(item: &Observation) -> bool {
    execution_equity_eligible(item) && item.replay_target(false).is_some()
}

pub(crate) fn rolling_cutoff(last: i64, range: &str) -> Result<i64, String> {
    let days = range.parse::<i64>().map_err(|e| e.to_string())?;
    Ok(canonical_time(parse_time(last)? - Duration::days(days)))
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

fn first_observation(c: &Connection, account: i64) -> rusqlite::Result<Option<i64>> {
    c.query_row(
        &format!(
            "SELECT min(first) FROM (
        SELECT min(created_at_us) AS first FROM executerecord
        WHERE account_id=?1 AND result_staged=0
        UNION ALL SELECT min(s.created_at_us) {MANUAL_ASSETS}
        UNION ALL SELECT min(cutoff_us) FROM account_settlement_equity WHERE account_id=?1)"
        ),
        [account],
        |r| r.get(0),
    )
}

impl RangeState {
    fn new(start: i64, initial_equity: Option<f64>, fee: f64) -> Result<Self, String> {
        Ok(Self {
            start,
            count: 0,
            invalid_assets: 0,
            end: None,
            baseline: None,
            days: BTreeMap::new(),
            executable: Participants::new(initial_equity, fee, false)?,
            target: Participants::new(initial_equity, fee, true)?,
            fallback_days: BTreeSet::new(),
            fallback_count: 0,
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

    fn push(&mut self, item: &Observation) -> Result<(), String> {
        if item.time < self.start {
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
        self.target.push(item)?;
        if participant && item.sizing_fallback {
            self.fallback_count += 1;
            self.fallback_days.insert(day.clone());
        }
        if self.baseline.is_some() {
            let sample = Sample::from_observation(item);
            // An incomplete replay must not hide a later account observation.
            self.days.insert(
                day,
                DaySamples {
                    last: sample.clone(),
                    participant: Some(sample),
                    closed: false,
                },
            );
        }
        Ok(())
    }

    // 基准保存在 analysis_state，展示时由读路径补入。暂存库只写交易日。
    fn finish(self, previous: Option<&Point>) -> Result<Vec<Point>, String> {
        let Some(base) = self.baseline else {
            return Ok(Vec::new());
        };
        let base_asset = base.asset.expect("positive baseline");
        let daily = self.executable.ledger.map(ReplayLedger::finish);
        let target_daily = self.target.ledger.map(ReplayLedger::finish);
        let mut points = Vec::with_capacity(self.days.len());
        let mut previous_asset = previous.map_or(Some(base_asset), |p| p.account_equity);
        let (mut portfolio, mut target_portfolio) = previous.map_or((Some(0.0), Some(0.0)), |p| {
            (p.portfolio_return, p.target_portfolio_return)
        });
        for (day, samples) in self.days {
            let last = samples.participant.unwrap_or(samples.last);
            let account = last.asset.map(|amount| amount / base_asset - 1.0);
            let account_daily = last.asset.and_then(|amount| {
                previous_asset
                    .filter(|previous| *previous > 0.0)
                    .map(|previous| amount / previous - 1.0)
            });
            previous_asset = last.asset;
            let close = replay_close(daily.as_ref(), &day, self.executable.start, portfolio)?;
            let target_close = replay_close(
                target_daily.as_ref(),
                &day,
                self.target.start,
                target_portfolio,
            )?;
            if let Some(close) = close {
                portfolio = close.cumulative_return;
            }
            if let Some(close) = target_close {
                target_portfolio = close.cumulative_return;
            }
            points.push(Point {
                sizing_fallback: self.fallback_days.contains(&day),
                date: day,
                observed_at: last.time,
                record_id: last.id,
                execution_id: last.execution_id,
                account_return: account,
                account_equity: last.asset,
                portfolio_return: close.and_then(|value| value.cumulative_return),
                account_daily_return: account_daily,
                portfolio_daily_return: close.and_then(|value| value.daily_return),
                target_portfolio_return: target_close.and_then(|value| value.cumulative_return),
                target_portfolio_daily_return: target_close.and_then(|value| value.daily_return),
                difference: account.and_then(|account| {
                    close.and_then(|value| value.cumulative_return.map(|r| account - r))
                }),
            });
        }
        Ok(points)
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

pub(crate) mod incremental;
