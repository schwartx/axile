//! 上海五字段 Cron。星期一为零，日期和星期同时匹配，多条规则取并集。
use crate::runtime::{clock::Local, Error, Result};
use chrono::{Datelike, Duration, Timelike};

#[derive(Default, PartialEq)]
pub struct Cron(Vec<Rule>);
#[derive(Clone, PartialEq)]
struct Rule {
    minutes: u64,
    hours: u64,
    days: u64,
    months: u64,
    weekdays: u64,
    last: bool,
}

const MONTHS: [&str; 12] = [
    "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
];
const DAYS: [&str; 7] = ["mon", "tue", "wed", "thu", "fri", "sat", "sun"];

fn field(text: &str, min: u32, max: u32, names: &[&str]) -> Result<u64> {
    let invalid = || Error::invalid(format!("无效 Cron 字段 {text}"));
    let number = |s: &str| {
        s.parse::<u32>()
            .ok()
            .or_else(|| {
                names
                    .iter()
                    .position(|n| n.eq_ignore_ascii_case(s))
                    .map(|n| n as u32 + min)
            })
            .ok_or_else(invalid)
    };
    let mut mask = 0;
    for part in text.split(',') {
        let (range, step) = match part.split_once('/') {
            Some((s, step)) => (s, step.parse::<u32>().map_err(|_| invalid())?),
            None => (part, 1),
        };
        let (first, last) = if range == "*" {
            (min, max)
        } else if let Some((a, b)) = range.split_once('-') {
            (number(a)?, number(b)?)
        } else {
            let n = number(range)?;
            (n, if part.contains('/') { max } else { n })
        };
        if step == 0
            || first < min
            || last > max
            || first > last
            || (part.contains('/') && step > last - first)
        {
            return Err(invalid());
        }
        for n in (first..=last).step_by(step as usize) {
            mask |= 1 << n;
        }
    }
    Ok(mask)
}

impl Cron {
    pub fn parse(text: &str) -> Result<Self> {
        let mut rules = Vec::new();
        for part in text.split('|').map(str::trim).filter(|s| !s.is_empty()) {
            let fields: Vec<_> = part.split_whitespace().collect();
            let [minute, hour, day, month, weekday] = fields.as_slice() else {
                return Err(Error::invalid("Cron 应有五个字段"));
            };
            let mut last = false;
            let mut days = 0;
            for item in day.split(',') {
                if item.eq_ignore_ascii_case("last") {
                    last = true;
                } else {
                    days |= field(item, 1, 31, &[])?;
                }
            }
            rules.push(Rule {
                minutes: field(minute, 0, 59, &[])?,
                hours: field(hour, 0, 23, &[])?,
                days,
                months: field(month, 1, 12, &MONTHS)?,
                weekdays: field(weekday, 0, 6, &DAYS)?,
                last,
            });
        }
        if !text.trim().is_empty() && rules.is_empty() {
            return Err(Error::invalid("空 Cron 表达式"));
        }
        Ok(Self(rules))
    }
    pub(super) fn stock_sessions(&mut self, options: &serde_json::Value) -> Result<()> {
        // 先从普通 Cron 剔除竞价分钟，再加入各阶段指定的唯一基础点。
        let mut extra = Vec::new();
        for (name, start, end) in axile_accounting::china_stock::SPECIAL {
            if axile_accounting::china_stock::is_auction(name) {
                self.exclude_minutes(start, end);
            }
            let phase = &options[name];
            if phase["enabled"] == true {
                let at = phase["time"]
                    .as_str()
                    .map(super::minute)
                    .transpose()?
                    .unwrap_or(start);
                extra.extend(Self::parse(&format!("{} {} * * *", at % 60, at / 60))?.0);
            }
        }
        self.0.extend(extra);
        Ok(())
    }

    fn exclude_minutes(&mut self, start: u16, end: u16) {
        debug_assert_eq!(start / 60, (end - 1) / 60);
        let hour = 1 << (start / 60);
        let mask = ((1 << (end - start)) - 1) << (start % 60);
        let mut split = Vec::new();
        for rule in &mut self.0 {
            if rule.hours & hour != 0 && rule.minutes & mask != 0 {
                split.push(Rule {
                    hours: hour,
                    minutes: rule.minutes & !mask,
                    ..rule.clone()
                });
                rule.hours &= !hour;
            }
        }
        self.0.extend(split);
        self.0.retain(|r| r.hours != 0 && r.minutes != 0);
    }

    pub fn scheduled(&self) -> bool {
        !self.0.is_empty()
    }
    pub fn next(&self, from: Local, exclusive: bool) -> Option<Local> {
        let mut minute = from.with_nanosecond(0)?.with_second(0)?;
        if exclusive || minute < from {
            minute += Duration::minutes(1);
        }
        self.0
            .iter()
            .filter_map(|rule| rule.find(minute, false))
            .min()
    }
    pub fn latest(&self, now: Local) -> Option<Local> {
        let minute = now.with_nanosecond(0)?.with_second(0)?;
        self.0
            .iter()
            .filter_map(|rule| rule.find(minute, true))
            .max()
    }
}

impl Rule {
    fn find(&self, from: Local, backwards: bool) -> Option<Local> {
        let mut date = from.date_naive();
        // 公历 400 年为完整周期。无解的日期组合不产生下一个计划点。
        for _ in 0..=146097 {
            let match_day =
                self.days & (1 << date.day()) != 0 || (self.last && date.succ_opt()?.day() == 1);
            if self.months & (1 << date.month()) != 0
                && match_day
                && self.weekdays & (1 << date.weekday().num_days_from_monday()) != 0
            {
                for i in 0..24 {
                    let hour = if backwards { 23 - i } else { i };
                    if self.hours & (1 << hour) == 0 {
                        continue;
                    }
                    let mut minutes = self.minutes;
                    if date == from.date_naive() {
                        if (backwards && hour > from.hour()) || (!backwards && hour < from.hour()) {
                            continue;
                        }
                        if hour == from.hour() {
                            minutes &= if backwards {
                                (1u64 << (from.minute() + 1)) - 1
                            } else {
                                u64::MAX << from.minute()
                            };
                        }
                    }
                    if minutes == 0 {
                        continue;
                    }
                    let minute = if backwards {
                        63 - minutes.leading_zeros()
                    } else {
                        minutes.trailing_zeros()
                    };
                    return date
                        .and_hms_opt(hour, minute, 0)?
                        .and_local_timezone(*from.offset())
                        .single();
                }
            }
            date = if backwards {
                date.pred_opt()?
            } else {
                date.succ_opt()?
            };
        }
        None
    }
}
