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

#[derive(Clone)]
pub struct MarketSession {
    pub schedule: MarketSchedule,
    pub day: NaiveDate,
    pub status: CalendarStatus,
    pub opens: Option<Local>,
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

    /// 常规交易使用合约本身的时段。账户排程仍可传入市场级窗口及启用的竞价阶段。
    pub fn regular_session(self, symbol: &str, point: Local) -> Result<MarketSession, String> {
        let windows = self.regular_windows(symbol)?;
        let market = self.market_session(point, windows);
        if market.status == CalendarStatus::Unavailable {
            return Err("交易日历不可用，无法确认交易时段".into());
        }
        Ok(market)
    }

    fn regular_windows(self, symbol: &str) -> Result<&'static [(u16, u16)], String> {
        match self {
            Self::Unrestricted => Ok(&[]),
            Self::CnStock => Ok(&china_stock::REGULAR),
            Self::CnFutures => contract_windows(symbol),
        }
    }

    /// 返回与 [from, until) 相交的第一个常规交易窗口和交易日。
    /// 保留窗口实际开盘点，回放跳过午休时仍可识别旧报价和过期信号。
    pub fn next_window(
        self,
        symbol: &str,
        from: Local,
        until: Local,
    ) -> Result<Option<(Local, Local, NaiveDate)>, String> {
        let mut at = from;
        while at < until {
            let market = self.regular_session(symbol, at)?;
            if market.allows(at) {
                return Ok(Some((
                    market.opens.unwrap_or(at),
                    market.closes.unwrap_or(until),
                    market.day,
                )));
            }
            let minute = time(at);
            let next = self
                .regular_windows(symbol)?
                .iter()
                .map(|&(start, _)| if start > minute { start } else { start + 1440 })
                .min()
                .ok_or("缺少合约交易时段")?;
            at = midnight(at) + Duration::minutes(next.into());
        }
        Ok(None)
    }

    pub fn market_session(self, point: Local, windows: &[(u16, u16)]) -> MarketSession {
        let date = point.date_naive();
        let minute = time(point);
        let (opens, closes) = bounds(point, windows).unzip();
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
            opens,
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
            || (self.status == CalendarStatus::Open
                && self.opens.is_some_and(|start| start <= now)
                && self.closes.is_some_and(|end| now < end))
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
        Ok(match bounds(now, contract_windows(symbol)?) {
            Some((_, end)) => ProductSession::Open(Some(end.timestamp())),
            None => ProductSession::Closed,
        })
    }
}

fn bounds(point: Local, windows: &[(u16, u16)]) -> Option<(Local, Local)> {
    let minute = time(point);
    windows.iter().find_map(|&(start, end)| {
        let close = session_end(start, end, minute)?;
        let open = i64::from(start) - if start > minute { 1440 } else { 0 };
        let base = midnight(point);
        Some((
            base + Duration::minutes(open),
            base + Duration::minutes(close.into()),
        ))
    })
}

fn contract_windows(symbol: &str) -> Result<china_futures::Windows, String> {
    // 风控允许品种代码，实际报单必须是带月份的合约。
    let unknown = || format!("{symbol} 未配置合约交易时段");
    futures::contract_prefix(symbol).ok_or_else(unknown)?;
    let (_, _, windows) = china_futures::scope(symbol).ok_or_else(unknown)?;
    Ok(windows)
}
