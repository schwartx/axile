//! 只读预览与账户共享 Cron、市场判断及补发截止时间，不创建账户或持久化任务。
use super::{effective, market, midnight, plan_steps, time, Cron, Local};
use crate::runtime::{clock::iso, Result};
use axile_accounting::market::{CalendarStatus, MarketSchedule, MarketSession};
use chrono::Duration;
use serde_json::{json, Value};

pub fn hhmm(minute: u16) -> String {
    format!("{:02}:{:02}", minute / 60 % 24, minute % 60)
}

pub fn phase_label(phase: &str) -> Option<&'static str> {
    match phase {
        "opening_cancelable" => Some("早盘集合竞价 · 可撤单"),
        "opening_locked" => Some("早盘集合竞价 · 不可撤单"),
        "closing_auction" => Some("收盘集合竞价"),
        "after_hours" => Some("盘后定价交易"),
        _ => None,
    }
}

pub fn validate_phase(name: &str, time: &str, enabled: bool) -> std::result::Result<(), String> {
    let (_, start, end) = axile_accounting::china_stock::SPECIAL
        .into_iter()
        .find(|(key, _, _)| *key == name)
        .ok_or_else(|| format!("未知交易阶段 {name}"))?;
    if name == "opening_locked" {
        if !(start..end).any(|m| time == hhmm(m)) {
            return Err(format!(
                "早盘不可撤单阶段触发时间须在 {}–{}",
                hhmm(start),
                hhmm(end - 1)
            ));
        }
    } else if time != hhmm(start) {
        return Err(format!("交易阶段 {name} 触发时间固定为 {}", hhmm(start)));
    }
    if name == "after_hours" && enabled {
        return Err("当前交易接口尚未验证盘后定价交易能力，暂不能启用".into());
    }
    Ok(())
}

pub struct SchedulePreview {
    schedule: MarketSchedule,
    windows: Vec<(u16, u16)>,
    cron: Cron,
    supplement: Option<(u8, u8)>,
}

impl SchedulePreview {
    fn market(&self, point: Local) -> MarketSession {
        self.schedule.market_session(point, &self.windows)
    }

    fn points(&self, base: Local, next: Option<Local>, market: &MarketSession) -> Vec<Local> {
        if let Some((count, interval)) = self.supplement.filter(|_| market.allows(base)) {
            return plan_steps(base, next, market.closes, count.into(), interval.into())
                .1
                .collect();
        }
        vec![base]
    }

    fn item(
        &self,
        market: &MarketSession,
        points: &[Local],
        index: usize,
        selected: bool,
    ) -> Value {
        let point = points[index];
        let allowed = market.allows(point);
        let unavailable = market.status == CalendarStatus::Unavailable;
        let calendar = self.schedule.calendar();
        json!({
            "scheduled_at": iso(point),
            "base_scheduled_at": (selected || self.supplement.is_some()).then(|| iso(points[0])),
            "index": index,
            "effective_count": points.len() - 1,
            "is_last": index + 1 == points.len(),
            "calendar_day": market.day.to_string(),
            "calendar_status": market.status.as_str(),
            "action": if allowed { "execute" } else { "skip" },
            "unavailable_reason": unavailable.then_some("uncovered"),
            "reason_code": (!allowed).then_some(market.reason),
            "calendar_id": calendar.map(|c| c.0),
            "label": calendar.map(|c| c.1),
            "phase_label": phase_label(market.phase),
        })
    }

    pub fn new(
        schedule: MarketSchedule,
        config: &Value,
        supplement: Option<(u8, u8)>,
    ) -> Result<Self> {
        let windows = market::windows(schedule, &config["broker_options"], false);
        let cron = Cron::parse(&effective(config, schedule)?)?;
        Ok(Self {
            schedule,
            windows,
            cron,
            supplement,
        })
    }

    pub fn calendar(&self) -> Option<(&'static str, &'static str)> {
        self.schedule.calendar()
    }

    pub fn status(&self, point: Local) -> CalendarStatus {
        self.market(point).status
    }

    pub fn page(
        &self,
        start: Local,
        exclusive: bool,
        limit: usize,
        selected: Option<Vec<Local>>,
    ) -> Vec<Value> {
        let mut items = Vec::new();
        if !self.cron.scheduled() {
            return items;
        }
        if let Some(bases) = selected {
            for base in bases {
                let market = self.market(base);
                let points = self.points(base, self.cron.next(base, true), &market);
                items.push(self.item(&market, &points, 0, true));
            }
        } else {
            // 补发不能越过下一基础点，所以最多只需回看上一组。
            let mut current = self
                .supplement
                .and_then(|_| self.cron.latest(start))
                .or_else(|| self.cron.next(start, exclusive));
            while let Some(base) = current {
                current = self.cron.next(base, true);
                let market = self.market(base);
                let points = self.points(base, current, &market);
                for (index, &point) in points.iter().enumerate() {
                    if point > start || (!exclusive && point == start) {
                        items.push(self.item(&market, &points, index, false));
                    }
                }
                if items.len() >= limit {
                    items.truncate(limit);
                    break;
                }
            }
        }
        items
    }

    pub fn next_times(&self, start: Local) -> (Vec<Local>, Vec<Local>) {
        let Some(first) = self.cron.next(start, false) else {
            return (Vec::new(), Vec::new());
        };
        let runs: Vec<_> = std::iter::successors(Some(first), |&at| self.cron.next(at, true))
            .take(3)
            .collect();
        let mut executions = Vec::new();
        let mut current = Some(first);
        while let Some(base) = current {
            if (base.date_naive() - first.date_naive()).num_days() > 400 {
                break;
            }
            let market = self.market(base);
            if !market.allows(base) {
                // 下一段可能是当天日盘，不能因凌晨无夜盘跳过整天。
                let minute = self
                    .windows
                    .iter()
                    .map(|w| w.0)
                    .filter(|&m| m > time(base))
                    .min()
                    .unwrap_or(1440);
                current = self
                    .cron
                    .next(midnight(base) + Duration::minutes(minute.into()), false);
                continue;
            }
            current = self.cron.next(base, true);
            executions.extend(self.points(base, current, &market));
            if executions.len() >= 3 {
                executions.truncate(3);
                break;
            }
        }
        (runs, executions)
    }
}
