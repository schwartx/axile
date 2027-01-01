//! Use the product calendar for durations. Store absolute deadlines so a restart
//! cannot grant another full time window to an existing order.
use super::*;
use crate::runtime::clock::local;
use axile_accounting::market::{CalendarStatus, MarketSchedule, ProductSession};

impl Checkpoint {
    pub(super) fn expire_through(&mut self, cutoff_us: i64) {
        for timer in self.timers.values_mut().filter(|t| t.due_us <= cutoff_us) {
            timer.expires_us = Some(timer.due_us);
        }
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
            || expires_us.is_some_and(|t| t < due_us)
            || chrono::DateTime::from_timestamp_micros(due_us).is_none()
        {
            return Err(Error::invalid("计时器时间无效"));
        }
        Ok(Self { due_us, expires_us })
    }

    /// Count only open minutes, including the product's own night cutoff.
    /// A day order which would run past today's last window expires at the cutoff.
    pub fn trading(
        schedule: MarketSchedule,
        symbol: &str,
        from_us: i64,
        minutes: u32,
        cutoff_us: i64,
    ) -> Result<Self> {
        Self::at(from_us, Some(cutoff_us))?;
        Self::at(cutoff_us, None)?;
        if minutes == 0 || cutoff_us.saturating_sub(from_us) > 7 * 86_400_000_000 {
            return Err(Error::invalid("交易计时需指定有效的本交易日截止时间"));
        }
        let windows = schedule.windows(|_| false);
        let mut cursor = from_us;
        let mut remaining = i64::from(minutes) * 60_000_000;
        let day = schedule.market_session(local(cursor), &windows).day;
        while cursor < cutoff_us {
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
                    if schedule != MarketSchedule::Unrestricted && session.day != day {
                        break;
                    }
                    let end = end.map_or(cutoff_us, |s| s * 1_000_000).min(cutoff_us);
                    if end <= cursor {
                        return Err(Error::invalid("无效合约交易窗口"));
                    }
                    if remaining <= end - cursor {
                        return Self::at(cursor + remaining, Some(cutoff_us));
                    }
                    remaining -= end - cursor;
                    cursor = end;
                }
                ProductSession::Closed => cursor = (cursor / 60_000_000 + 1) * 60_000_000,
            }
        }
        Self::at(cursor.min(cutoff_us), Some(cursor.min(cutoff_us)))
    }
}
