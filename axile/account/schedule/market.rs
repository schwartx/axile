use crate::runtime::{
    clock::{iso, Local},
    Account, Error, Result,
};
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
    phase: &'static str,
}

pub(super) const SPECIAL: [(&str, u16, u16); 4] = [
    ("opening_cancelable", 555, 560),
    ("opening_locked", 560, 565),
    ("closing_auction", 897, 900),
    ("after_hours", 905, 930),
];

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
        let mut result = vec![(570, 690), (780, 897)];
        for (name, start, end) in SPECIAL {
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

fn stock_phase(minute: u16) -> &'static str {
    match minute {
        555..560 => "opening_cancelable",
        560..565 => "opening_locked",
        565..570 => "opening_wait",
        570..690 => "continuous_0",
        780..897 => "continuous_1",
        897..900 => "closing_auction",
        905..930 => "after_hours",
        _ => "closed",
    }
}

impl Account {
    pub(crate) fn stock_auction(&self) -> bool {
        matches!(
            stock_phase(time(self.clock.shanghai())),
            "opening_cancelable" | "opening_locked" | "closing_auction"
        )
    }
    pub(crate) fn stock_cancel_allowed(&self) -> bool {
        let now = self.clock.shanghai();
        matches!(
            stock_phase(time(now)),
            "opening_cancelable" | "continuous_0" | "continuous_1"
        ) && self.calendar.day(now.date_naive()) == "available_open"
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
            phase: stock_phase(minute),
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
            market.day = start;
            market.status = self.calendar.day(start);
            market.reason = "CALENDAR.NO_NIGHT_SESSION";
            if market.status == "unavailable" {
                market.day += Duration::days(1);
            }
            if market.status != "available_open" {
                return Ok(market);
            }
            for n in 1..=14 {
                market.day = start + Duration::days(n);
                market.status = self.calendar.day(market.day);
                if market.status == "unavailable" {
                    return Ok(market);
                }
                if market.status == "available_open" {
                    if n != 1 && !(n == 3 && start.weekday().number_from_monday() == 5) {
                        market.status = "available_closed";
                    }
                    return Ok(market);
                }
            }
            market.day = start + Duration::days(1);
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
