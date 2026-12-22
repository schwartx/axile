use crate::runtime::{
    clock::{iso, Local},
    Account, Error, Result,
};
use axile_accounting::{
    calendar,
    china_futures::{MARKET_WINDOWS, NIGHT},
    china_stock,
    engine::session_end,
};
use chrono::{Duration, NaiveDate, Timelike};
use serde_json::{json, Value};

pub(in crate::runtime) fn trading_day(local: Local) -> Result<String> {
    calendar::trading_day(local.naive_local())
        .map(|day| day.format("%Y%m%d").to_string())
        .ok_or_else(|| Error::unavailable("交易日历不可用，无法确认交易日"))
}

fn day_status(open: Option<bool>) -> &'static str {
    match open {
        Some(true) => "available_open",
        Some(false) => "available_closed",
        None => "unavailable",
    }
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

pub struct Market {
    pub broker: String,
    pub session: String,
    pub day: NaiveDate,
    pub status: &'static str,
    pub closes: Option<Local>,
    pub reason: &'static str,
    pub calendar: String,
    pub label: String,
    pub phase: &'static str,
}

pub(super) fn minute(value: &str) -> Result<u16> {
    let invalid = || Error::invalid("无效的市场时间");
    let (h, m) = value.split_once(':').ok_or_else(invalid)?;
    let h: u16 = h.parse().map_err(|_| invalid())?;
    let m: u16 = m.parse().map_err(|_| invalid())?;
    if h >= 24 || m >= 60 {
        return Err(invalid());
    }
    Ok(h * 60 + m)
}

pub(super) fn time(local: Local) -> u16 {
    (local.hour() * 60 + local.minute()) as u16
}

pub(super) fn contains(at: u16, start: u16, end: u16) -> bool {
    session_end(start, end, at).is_some()
}

pub(super) fn midnight(local: Local) -> Local {
    local
        .date_naive()
        .and_hms_opt(0, 0, 0)
        .unwrap()
        .and_local_timezone(*local.offset())
        .unwrap()
}

pub(super) fn windows(
    broker: &str,
    descriptor: &Value,
    options: &Value,
    clear: bool,
) -> Result<Vec<(u16, u16)>> {
    if descriptor["session"] == "cn_stock" {
        let mut result = china_stock::REGULAR.to_vec();
        for (name, start, end) in china_stock::SPECIAL {
            if !clear && options[broker][name]["enabled"] == true {
                result.push((start, end));
            }
        }
        return Ok(result);
    }
    descriptor["windows"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|row| {
            Ok((
                minute(row[0].as_str().unwrap())?,
                minute(row[1].as_str().unwrap())?,
            ))
        })
        .collect()
}

impl Market {
    pub(super) fn at(
        broker: &str,
        descriptor: &Value,
        windows: &[(u16, u16)],
        point: Local,
    ) -> Self {
        let minute = time(point);
        let date = point.date_naive();
        let closes = (!windows.is_empty()).then(|| {
            windows
                .iter()
                .find_map(|&(start, end)| session_end(start, end, minute))
                .map_or(point, |end| {
                    midnight(point) + Duration::minutes(i64::from(end))
                })
        });
        let outside = closes == Some(point);
        let mut market = Market {
            broker: broker.into(),
            session: descriptor["session"].as_str().unwrap_or_default().into(),
            day: date,
            status: "not_required",
            closes,
            reason: "CALENDAR.SESSION_CLOSED",
            calendar: descriptor["calendar"].as_str().unwrap_or_default().into(),
            label: descriptor["label"].as_str().unwrap_or_default().into(),
            phase: china_stock::phase(minute),
        };
        if market.calendar.is_empty() {
            return market;
        }
        if market.calendar != "china" {
            market.status = "unavailable";
            return market;
        }
        if !outside && descriptor["night"] == true && contains(minute, NIGHT.0, NIGHT.1) {
            let start = date - Duration::days(i64::from(minute < NIGHT.1));
            let (day, open) = calendar::night_session(start);
            market.day = day;
            market.status = day_status(open);
            market.reason = "CALENDAR.NO_NIGHT_SESSION";
            return market;
        }
        market.status = day_status(calendar::is_trading_day(date));
        if outside && market.status == "available_open" {
            market.status = "available_closed";
        }
        if !outside && market.status == "available_closed" {
            market.reason = "CALENDAR.CLOSED";
        }
        market
    }

    pub fn allows(&self, now: Local) -> bool {
        matches!(self.status, "available_open" | "not_required")
            && self.closes.is_none_or(|end| now < end)
    }
    pub fn stamp(&self, account: &Account, data: &mut Value) {
        let now = account.clock.shanghai();
        data["now"] = json!(iso(now));
        data["calendar_status_by_broker"] = json!({(account.broker_type.clone()): if self.allows(now) {self.status} else {"available_closed"}});
    }
    pub fn stock_session(&self) -> Value {
        json!({"phase":self.phase,"trading_day":self.day.to_string()})
    }
    pub fn window(&self, now: Local) -> (String, bool, i64, u16, Option<i64>) {
        (
            self.session.clone(),
            self.allows(now),
            midnight(now).timestamp(),
            time(now),
            self.closes.map(|t| t.timestamp()),
        )
    }
}

impl Account {
    pub(crate) fn stock_valuation_window(&self, now: Local) -> (bool, i64) {
        let holiday = calendar::is_trading_day(now.date_naive()) == Some(false);
        let (closed, next) = china_stock::valuation_window(time(now), holiday);
        (closed, midnight(now).timestamp() + i64::from(next) * 60)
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
        self.descriptor()["settlement_queries"] == true
            && resting
            && calendar::is_trading_day(now.date_naive()).is_some()
    }
    pub(in crate::runtime) fn market_broker(&self, config: &Value) -> Result<String> {
        let broker = if self.descriptor()["signal"] == true {
            self.settings["markets"][config["market"].as_str().unwrap_or_default()]
                .as_str()
                .ok_or_else(|| Error::invalid("信号账户的市场尚未注册"))?
        } else {
            self.broker_type.as_str()
        };
        if self.settings["brokers"][broker].is_null() {
            return Err(Error::invalid(format!("未注册交易接口 {broker}")));
        }
        Ok(broker.to_owned())
    }

    pub(in crate::runtime) fn market(&self, point: Local, clear: bool) -> Result<Market> {
        let config = self.config.lock().unwrap();
        let broker = self.market_broker(&config)?;
        let descriptor = &self.settings["brokers"][&broker];
        let windows = windows(&broker, descriptor, &config["broker_options"], clear)?;
        drop(config);
        Ok(Market::at(&broker, descriptor, &windows, point))
    }

    pub(in crate::runtime) fn opening_delay(&self) -> Result<f64> {
        let now = self.clock.shanghai();
        let decision = self.market(now, false)?;
        if decision.status != "available_closed" {
            return Ok(0.);
        }
        let windows = windows(
            &decision.broker,
            &self.settings["brokers"][&decision.broker],
            &self.config.lock().unwrap()["broker_options"],
            false,
        )?;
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
        Ok((at - now).num_milliseconds() as f64 / 1000.)
    }
}
