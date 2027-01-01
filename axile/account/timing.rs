//! Resolve plugin and protection deadlines once, in account Unix microseconds.
//! Scheduling, cancellation and persistence stay with the consumers.
use super::{clock::local, Error, Result};
use axile_accounting::{
    china_futures, china_stock,
    market::{CalendarStatus, MarketSchedule, ProductSession},
};
use serde::{Deserialize, Serialize};

const MINUTE: i64 = 60_000_000;
const DAY: i64 = 1440 * MINUTE;

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum When {
    DueUs(i64),
    AfterUs(i64),
    Minutes(u32),
}

impl When {
    pub fn resolve(
        self,
        schedule: MarketSchedule,
        symbol: &str,
        from_us: i64,
        expires_us: Option<i64>,
    ) -> Result<Timer> {
        match self {
            Self::DueUs(at) => Timer::at(at, expires_us),
            Self::AfterUs(delay) => {
                let at = from_us
                    .checked_add(delay)
                    .filter(|_| delay >= 0)
                    .ok_or_else(|| Error::invalid("无效的相对时间"))?;
                Timer::at(at, expires_us)
            }
            Self::Minutes(minutes) => trading(schedule, symbol, from_us, minutes, expires_us),
        }
    }

    // Driver and its cancellation queue use monotonic seconds.
    pub fn deadline(
        self,
        schedule: MarketSchedule,
        symbol: &str,
        from_us: i64,
        monotonic: f64,
    ) -> Result<f64> {
        let timer = self.resolve(schedule, symbol, from_us, None)?;
        Ok(monotonic + (timer.due_us - from_us).max(0) as f64 / 1e6)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Timer {
    pub due_us: i64,
    /// After this instant report expiration instead of firing a stale action.
    pub expires_us: Option<i64>,
}

impl Timer {
    pub fn at(due_us: i64, expires_us: Option<i64>) -> Result<Self> {
        if due_us < 0
            || expires_us
                .is_some_and(|t| t < due_us || chrono::DateTime::from_timestamp_micros(t).is_none())
            || chrono::DateTime::from_timestamp_micros(due_us).is_none()
        {
            return Err(Error::invalid("计时器时间无效"));
        }
        Ok(Self { due_us, expires_us })
    }
}

// A cutoff bounds a day timer. Unbounded waits can continue next trading day.
fn trading(
    schedule: MarketSchedule,
    symbol: &str,
    from_us: i64,
    minutes: u32,
    cutoff: Option<i64>,
) -> Result<Timer> {
    Timer::at(from_us, cutoff)?;
    if minutes == 0 || cutoff.is_some_and(|end| end - from_us > 7 * DAY) {
        return Err(Error::invalid("交易分钟或截止时间无效"));
    }
    let limit = cutoff.unwrap_or(from_us + 31 * DAY);
    Timer::at(limit, None)?;
    let windows = schedule.windows(|_| false);
    let mut cursor = from_us;
    let mut remaining = i64::from(minutes) * MINUTE;
    let day = schedule.market_session(local(cursor), &windows).day;
    while cursor < limit {
        let now = local(cursor);
        let session = schedule.market_session(now, &windows);
        if session.status == CalendarStatus::Unavailable {
            return Err(Error::unavailable("缺少交易日历，不能推算截止时间"));
        }
        match session
            .product_session(symbol, now)
            .map_err(Error::invalid)?
        {
            ProductSession::Open(end) => {
                if cutoff.is_some()
                    && schedule != MarketSchedule::Unrestricted
                    && session.day != day
                {
                    break;
                }
                let end = end.map_or(limit, |s| s * 1_000_000).min(limit);
                if end <= cursor {
                    return Err(Error::invalid("无效合约交易窗口"));
                }
                if remaining <= end - cursor {
                    return Timer::at(cursor + remaining, cutoff);
                }
                remaining -= end - cursor;
                cursor = end;
            }
            ProductSession::Closed => cursor += MINUTE - cursor.rem_euclid(MINUTE),
        }
    }
    if cutoff.is_none() {
        return Err(Error::invalid("交易计时超出 31 天范围"));
    }
    let end = cursor.min(limit);
    Timer::at(end, Some(end))
}

// 夜盘的日盘收盘时间属于其交易日，股票收盘含收盘集合竞价。
pub(super) fn day_close(schedule: MarketSchedule, symbol: &str, from_us: i64) -> Result<i64> {
    Timer::at(from_us, None)?;
    let end = match schedule {
        MarketSchedule::CnFutures => china_futures::scope(symbol).and_then(|(_, _, w)| {
            w.iter()
                .filter(|(s, _)| *s < china_futures::NIGHT.0)
                .map(|(_, e)| *e)
                .max()
        }),
        MarketSchedule::CnStock => china_stock::SPECIAL
            .iter()
            .find(|(name, ..)| *name == "closing_auction")
            .map(|(_, _, end)| *end),
        _ => None,
    }
    .ok_or_else(|| Error::invalid("无法确定合约收盘时间"))?;
    let now = local(from_us);
    let session = schedule.market_session(now, &schedule.windows(|_| false));
    if session.status == CalendarStatus::Unavailable {
        return Err(Error::unavailable("缺少交易日历，不能确定收盘时间"));
    }
    Ok(session
        .day
        .and_hms_opt((end / 60).into(), (end % 60).into(), 0)
        .unwrap()
        .and_local_timezone(*now.offset())
        .unwrap()
        .timestamp_micros())
}
