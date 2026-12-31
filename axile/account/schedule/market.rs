use crate::runtime::{
    clock::{iso, Local},
    Account, Error, Result,
};
use axile_accounting::{
    calendar,
    china_futures::{MARKET_WINDOWS, NIGHT},
    china_stock,
    engine::session_end,
    market::{midnight, time, CalendarStatus, MarketSchedule, MarketSession, ProductSession},
};
use chrono::{Duration, NaiveDate};
use serde_json::{json, Value};

pub(in crate::runtime) fn trading_day(local: Local) -> Result<String> {
    calendar::trading_day(local.naive_local())
        .map(|day| day.format("%Y%m%d").to_string())
        .ok_or_else(|| Error::unavailable("交易日历不可用，无法确认交易日"))
}

/// 仅无夜盘品种在上个日盘收盘至本交易日开盘之间可用参考货值。
pub(in crate::runtime) fn reference_day(
    now: Local,
    day: NaiveDate,
    windows: axile_accounting::china_futures::Windows,
) -> Option<NaiveDate> {
    let open = windows.first()?.0;
    if open >= NIGHT.0 || calendar::is_trading_day(day) != Some(true) {
        return None;
    }
    let previous = calendar::previous_trading_day(day)?;
    let current = (now.date_naive(), time(now));
    (current >= (previous, windows.last()?.1) && current < (day, open)).then_some(previous)
}

/// 休市可以沿用同交易日的成交价，跨结算日则必须更新持仓基准。
pub(in crate::runtime) fn futures_valuation_window(
    now: Local,
    day: NaiveDate,
    windows: axile_accounting::china_futures::Windows,
) -> (bool, bool, Option<f64>) {
    let minute = time(now);
    let date = now.date_naive();
    let night = windows.iter().find(|&&(start, _)| start >= NIGHT.0);
    let next = windows
        .iter()
        .flat_map(|&(a, b)| [a, b])
        .map(|m| if m > minute { m } else { m + 1440 })
        .min()
        .map(|m| (midnight(now).timestamp() + i64::from(m) * 60) as f64);
    if date > day || (date == day && night.is_some_and(|&(start, _)| minute >= start)) {
        let Some(following) = calendar::next_trading_day(day) else {
            return (false, true, next);
        };
        if date >= following || (night.is_some() && calendar::regular_night(day, following)) {
            return (false, false, None);
        }
    }
    let closed = match windows.iter().find(|&&(a, b)| contains(minute, a, b)) {
        None => true,
        Some(&(start, _)) if start >= NIGHT.0 => {
            let evening = date - Duration::days(i64::from(minute < start));
            calendar::night_session(evening).1 == Some(false)
        }
        Some(_) => calendar::is_trading_day(date) == Some(false),
    };
    (closed, true, next)
}

pub(super) fn minute(value: &str) -> Result<u16> {
    let invalid = || Error::invalid("算法时段必须使用 HH:MM 格式，范围 00:00–23:59");
    let (h, m) = value.split_once(':').ok_or_else(invalid)?;
    if h.len() != 2 || m.len() != 2 || !h.bytes().chain(m.bytes()).all(|c| c.is_ascii_digit()) {
        return Err(invalid());
    }
    let h: u16 = h.parse().map_err(|_| invalid())?;
    let m: u16 = m.parse().map_err(|_| invalid())?;
    if h >= 24 || m >= 60 {
        return Err(invalid());
    }
    Ok(h * 60 + m)
}

pub(super) fn contains(at: u16, start: u16, end: u16) -> bool {
    session_end(start, end, at).is_some()
}

pub(super) fn windows(schedule: MarketSchedule, options: &Value, clear: bool) -> Vec<(u16, u16)> {
    schedule.windows(|name| !clear && options["gm"][name]["enabled"] == true)
}

impl Account {
    pub(in crate::runtime) fn stamp_market(&self, market: &MarketSession, data: &mut Value) {
        let now = self.clock.shanghai();
        data["now"] = json!(iso(now));
        data["market_open"] = json!(market.allows(now));
    }

    pub(crate) fn stock_valuation_window(&self, now: Local) -> (bool, i64) {
        let holiday = calendar::is_trading_day(now.date_naive()) == Some(false);
        let (closed, next) = china_stock::valuation_window(time(now), holiday);
        (closed, midnight(now).timestamp() + i64::from(next) * 60)
    }

    pub(in crate::runtime) fn symbol_open(&self, symbol: &str) -> Result<bool> {
        let point = self.clock.shanghai();
        self.market(point, true)
            .product_session(symbol, point)
            .map(|s| matches!(s, ProductSession::Open(_)))
            .map_err(Error::unavailable)
    }

    pub(crate) fn stock_auction(&self) -> bool {
        china_stock::is_auction(china_stock::phase(time(self.clock.shanghai())))
    }
    pub(crate) fn stock_cancel_allowed(&self) -> bool {
        let now = self.clock.shanghai();
        china_stock::can_cancel(china_stock::phase(time(now)))
            && calendar::is_trading_day(now.date_naive()) == Some(true)
    }

    pub(in crate::runtime) fn after_close(&self) -> bool {
        let now = self.clock.shanghai();
        let minute = time(now);
        // 午休仍需在线，盘前半小时开始准备。
        let [morning, afternoon, night] = MARKET_WINDOWS;
        let resting = (night.1..morning.0 - super::PREPARE).contains(&minute)
            || (afternoon.1..night.0 - super::PREPARE).contains(&minute);
        self.plugin.manifest["settlement_queries"] == true
            && resting
            && calendar::is_trading_day(now.date_naive()).is_some()
    }
    pub(in crate::runtime) fn market(&self, point: Local, clear: bool) -> MarketSession {
        let windows = windows(
            self.market_schedule,
            &self.config.lock().unwrap()["broker_options"],
            clear,
        );
        self.market_schedule.market_session(point, &windows)
    }

    pub(in crate::runtime) fn opening_delay(&self) -> f64 {
        let now = self.clock.shanghai();
        let windows = windows(
            self.market_schedule,
            &self.config.lock().unwrap()["broker_options"],
            false,
        );
        let decision = self.market_schedule.market_session(now, &windows);
        if decision.status == CalendarStatus::Unavailable || decision.allows(now) {
            return 0.;
        }
        let at = windows
            .into_iter()
            .map(|(m, _)| {
                let at = midnight(now) + Duration::minutes(m as i64);
                if at > now {
                    at
                } else {
                    at + Duration::days(1)
                }
            })
            .min()
            .unwrap_or_else(|| midnight(now) + Duration::days(1));
        (at - now).num_milliseconds() as f64 / 1000.
    }
}
