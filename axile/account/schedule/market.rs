use crate::runtime::{
    clock::{iso, Local},
    Account, Error, Result,
};
use axile_accounting::china_stock;
use chrono::{Datelike, Duration, NaiveDate, Timelike};
use serde_json::{json, Value};
use std::collections::HashSet;

pub struct Calendar {
    holidays: HashSet<NaiveDate>,
    end: i32,
}

impl Calendar {
    pub fn new(settings: &Value) -> Result<Self> {
        let mut holidays = HashSet::new();
        for date in settings["holidays"].as_array().into_iter().flatten() {
            holidays.insert(
                date.as_str()
                    .unwrap()
                    .parse::<NaiveDate>()
                    .map_err(|e| Error::invalid(e.to_string()))?,
            );
        }
        let end = holidays.iter().map(|d| d.year()).max().unwrap_or_default();
        Ok(Self { holidays, end })
    }
    fn day(&self, date: NaiveDate) -> &'static str {
        if !(2003..=self.end).contains(&date.year()) {
            "unavailable"
        } else if self.holidays.contains(&date) || date.weekday().number_from_monday() > 5 {
            "available_closed"
        } else {
            "available_open"
        }
    }
    fn following(&self, start: NaiveDate) -> (NaiveDate, &'static str) {
        for n in 1..=14 {
            let day = start + Duration::days(n);
            let status = self.day(day);
            if status != "available_closed" {
                return (day, status);
            }
        }
        (start + Duration::days(1), "available_closed")
    }

    fn regular_night(start: NaiveDate, day: NaiveDate) -> bool {
        let gap = (day - start).num_days();
        gap == 1 || (gap == 3 && start.weekday() == chrono::Weekday::Fri)
    }

    fn night(&self, start: NaiveDate) -> (NaiveDate, &'static str) {
        match self.day(start) {
            "available_closed" => return (start, "available_closed"),
            "unavailable" => return (start + Duration::days(1), "unavailable"),
            _ => (),
        }
        let (day, status) = self.following(start);
        if status == "available_open" && !Self::regular_night(start, day) {
            return (day, "available_closed");
        }
        (day, status)
    }

    /// 休市可以沿用同交易日的成交价，跨结算日则必须更新持仓基准。
    pub(in crate::runtime) fn futures_valuation_window(
        &self,
        now: Local,
        day: NaiveDate,
        windows: axile_accounting::china_futures::Windows,
    ) -> (bool, bool, Option<f64>) {
        let minute = time(now);
        let date = now.date_naive();
        let night = windows.iter().find(|&&(start, _)| start >= 1260);
        let next = windows
            .iter()
            .flat_map(|&(a, b)| [a, b])
            .map(|m| if m > minute { m } else { m + 1440 })
            .min()
            .map(|m| (midnight(now).timestamp() + i64::from(m) * 60) as f64);
        if date > day || (date == day && night.is_some_and(|&(start, _)| minute >= start)) {
            let (following, status) = self.following(day);
            if status != "available_open" {
                return (false, true, next);
            }
            if date >= following || (night.is_some() && Self::regular_night(day, following)) {
                return (false, false, None);
            }
        }
        let closed = match windows.iter().find(|&&(a, b)| contains(minute, a, b)) {
            None => true,
            Some(&(start, _)) if start >= 1260 => {
                let evening = date - Duration::days(i64::from(minute < start));
                self.night(evening).1 == "available_closed"
            }
            Some(_) => self.day(date) == "available_closed",
        };
        (closed, true, next)
    }

    pub fn trading_day(&self, local: Local) -> Result<String> {
        let start = local.date_naive() + Duration::days(i64::from(local.hour() >= 20));
        for n in 0..15 {
            let day = start + Duration::days(n);
            match self.day(day) {
                "available_open" => return Ok(day.format("%Y%m%d").to_string()),
                "unavailable" => break,
                _ => (),
            }
        }
        Err(Error::unavailable("交易日历不可用，无法确认交易日"))
    }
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
    if start < end {
        (start..end).contains(&at)
    } else {
        at >= start || at < end
    }
}

pub(super) fn midnight(local: Local) -> Local {
    local
        .date_naive()
        .and_hms_opt(0, 0, 0)
        .unwrap()
        .and_local_timezone(*local.offset())
        .unwrap()
}

fn windows(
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
        let holiday = self.calendar.day(now.date_naive()) == "available_closed";
        let (closed, next) = china_stock::valuation_window(time(now), holiday);
        (closed, midnight(now).timestamp() + i64::from(next) * 60)
    }

    pub(crate) fn stock_auction(&self) -> bool {
        china_stock::is_auction(china_stock::phase(time(self.clock.shanghai())))
    }
    pub(crate) fn stock_cancel_allowed(&self) -> bool {
        let now = self.clock.shanghai();
        china_stock::can_cancel(china_stock::phase(time(now)))
            && self.calendar.day(now.date_naive()) == "available_open"
    }

    pub(in crate::runtime) fn after_close(&self) -> bool {
        let now = self.clock.shanghai();
        self.descriptor()["settlement_queries"] == true
            && matches!(time(now),150..510|915..1230)
            && self.calendar.day(now.date_naive()) != "unavailable"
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
        let minute = time(point);
        let date = point.date_naive();
        let mut closes = None;
        let mut outside = false;
        if !windows.is_empty() {
            closes = windows
                .iter()
                .find(|&&(a, b)| contains(minute, a, b))
                .map(|&(_, end)| {
                    midnight(point)
                        + Duration::minutes(end as i64)
                        + Duration::days(i64::from(end <= minute))
                });
            outside = closes.is_none();
            if outside {
                closes = Some(point);
            }
        }
        let mut market = Market {
            broker,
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
            return Ok(market);
        }
        if market.calendar != "china" {
            market.status = "unavailable";
            return Ok(market);
        }
        if !outside && descriptor["night"] == true && !(150..1260).contains(&minute) {
            let start = date - Duration::days(i64::from(minute < 150));
            (market.day, market.status) = self.calendar.night(start);
            market.reason = "CALENDAR.NO_NIGHT_SESSION";
            return Ok(market);
        }
        market.status = self.calendar.day(date);
        if outside && market.status == "available_open" {
            market.status = "available_closed";
        }
        if !outside && market.status == "available_closed" {
            market.reason = "CALENDAR.CLOSED";
        }
        Ok(market)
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
