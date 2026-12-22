//! 市场决定交易日和交易窗口，调用方只负责指定已开启的股票特殊阶段。
use crate::{calendar, china_futures, china_stock, engine::session_end, futures};
use chrono::{DateTime, Duration, FixedOffset, NaiveDate, Timelike};
use std::str::FromStr;

type Local = DateTime<FixedOffset>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MarketSchedule {
    CnStock,
    CnFutures,
    Unrestricted,
}

impl FromStr for MarketSchedule {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, String> {
        match value {
            "cn_stock" => Ok(Self::CnStock),
            "cn_futures" => Ok(Self::CnFutures),
            "unrestricted" => Ok(Self::Unrestricted),
            _ => Err(format!("未注册市场时间规则 {value}")),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum CalendarStatus {
    Open,
    Closed,
    Unavailable,
    NotRequired,
}

impl CalendarStatus {
    fn from_day(open: Option<bool>) -> Self {
        match open {
            Some(true) => Self::Open,
            Some(false) => Self::Closed,
            None => Self::Unavailable,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Open => "available_open",
            Self::Closed => "available_closed",
            Self::Unavailable => "unavailable",
            Self::NotRequired => "not_required",
        }
    }
}

pub struct MarketSession {
    pub schedule: MarketSchedule,
    pub day: NaiveDate,
    pub status: CalendarStatus,
    pub closes: Option<Local>,
    pub phase: &'static str,
    pub reason: &'static str,
}

pub enum ProductSession {
    Closed,
    Open(Option<i64>),
}

pub fn time(local: Local) -> u16 {
    (local.hour() * 60 + local.minute()) as u16
}

pub fn midnight(local: Local) -> Local {
    local
        .date_naive()
        .and_hms_opt(0, 0, 0)
        .unwrap()
        .and_local_timezone(*local.offset())
        .unwrap()
}

impl MarketSchedule {
    pub fn calendar(self) -> Option<(&'static str, &'static str)> {
        match self {
            Self::CnStock | Self::CnFutures => Some(("china", "中国交易日历")),
            Self::Unrestricted => None,
        }
    }

    pub fn calendar_day(self, day: NaiveDate) -> CalendarStatus {
        if self.calendar().is_none() {
            return CalendarStatus::NotRequired;
        }
        CalendarStatus::from_day(calendar::is_trading_day(day))
    }

    pub fn windows(self, enabled: impl Fn(&str) -> bool) -> Vec<(u16, u16)> {
        match self {
            Self::CnFutures => china_futures::MARKET_WINDOWS.to_vec(),
            Self::CnStock => china_stock::REGULAR
                .into_iter()
                .chain(
                    china_stock::SPECIAL
                        .into_iter()
                        .filter_map(|(name, start, end)| enabled(name).then_some((start, end))),
                )
                .collect(),
            Self::Unrestricted => Vec::new(),
        }
    }

    pub fn market_session(self, point: Local, windows: &[(u16, u16)]) -> MarketSession {
        let date = point.date_naive();
        let minute = time(point);
        let closes = windows
            .iter()
            .find_map(|&(start, end)| session_end(start, end, minute))
            .map(|end| midnight(point) + Duration::minutes(end.into()));
        let (start, end) = china_futures::NIGHT;
        let night = self == Self::CnFutures && session_end(start, end, minute).is_some();
        let (day, status) = if night {
            // 午夜后仍应从前一自然日晚间判断夜盘，不能按周六或节假日直接拒绝。
            let evening = date - Duration::days(i64::from(minute < end));
            let (day, open) = calendar::night_session(evening);
            (day, CalendarStatus::from_day(open))
        } else {
            (date, self.calendar_day(date))
        };
        let reason = match status {
            CalendarStatus::Unavailable => "CALENDAR.UNAVAILABLE",
            CalendarStatus::Closed if night => "CALENDAR.NO_NIGHT_SESSION",
            CalendarStatus::Closed if closes.is_some() => "CALENDAR.CLOSED",
            _ => "CALENDAR.SESSION_CLOSED",
        };
        MarketSession {
            schedule: self,
            day,
            status,
            closes,
            reason,
            phase: if self == Self::CnStock {
                china_stock::phase(minute)
            } else {
                ""
            },
        }
    }
}

impl MarketSession {
    pub fn allows(&self, now: Local) -> bool {
        self.status == CalendarStatus::NotRequired
            || (self.status == CalendarStatus::Open && self.closes.is_some_and(|end| now < end))
    }

    pub fn product_session(&self, symbol: &str, now: Local) -> Result<ProductSession, String> {
        if self.status == CalendarStatus::Unavailable {
            return Err("交易日历不可用，无法确认交易时段".into());
        }
        if !self.allows(now) {
            return Ok(ProductSession::Closed);
        }
        if self.schedule != MarketSchedule::CnFutures {
            return Ok(ProductSession::Open(self.closes.map(|t| t.timestamp())));
        }
        // 风控允许品种代码，实际报单必须是带月份的合约。
        let unknown = || format!("{symbol} 未配置合约交易时段");
        futures::contract_prefix(symbol.rsplit('.').next().unwrap_or_default())
            .ok_or_else(unknown)?;
        let (_, _, windows) = china_futures::scope(symbol).ok_or_else(unknown)?;
        let minute = time(now);
        let Some(end) = windows
            .iter()
            .find_map(|&(start, end)| session_end(start, end, minute))
        else {
            return Ok(ProductSession::Closed);
        };
        Ok(ProductSession::Open(Some(
            midnight(now).timestamp() + i64::from(end) * 60,
        )))
    }
}
