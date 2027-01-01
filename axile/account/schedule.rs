//! 空闲时错过的基础点合并到最近一次，执行期间错过的基础点记为忙碌跳过。
mod cron;
mod market;
pub mod preview;
use super::{
    clock::{iso, local, Local},
    db,
    execution::Command,
    id, pb, Account, Error, Permit, Result, Topic,
};
use axile_accounting::china_futures::{MARKET_WINDOWS, NIGHT};
use axile_accounting::market::{midnight, time, MarketSchedule, MarketSession};
use chrono::Duration;
pub use cron::Cron;
use market::{contains, minute};
pub(super) use market::{futures_valuation_window, reference_day, trading_day};
use serde_json::{json, Value};
use std::sync::Arc;
use uuid::Uuid;

/// 每日时段按起点排序。检查下一段的起点时，最后一段也要检查次日第一段。
pub(super) fn validate_algorithm_schedule(rules: &[Value]) -> Result<()> {
    let mut periods = Vec::with_capacity(rules.len());
    for rule in rules {
        let invalid = || Error::invalid("算法时段必须且只能包含 start、end 和 algorithm");
        let fields = rule.as_object().ok_or_else(invalid)?;
        let start = rule["start"].as_str().ok_or_else(invalid)?;
        let end = rule["end"].as_str().ok_or_else(invalid)?;
        if fields.len() != 3 || !rule["algorithm"].is_object() {
            return Err(invalid());
        }
        let (a, b) = (minute(start)?, minute(end)?);
        if a == b {
            return Err(Error::invalid("时段开始和结束不能相同"));
        }
        periods.push((a, b, start, end));
    }
    if periods.len() > 1 {
        periods.sort_unstable_by_key(|p| p.0);
        for (i, &(a, b, start, end)) in periods.iter().enumerate() {
            let (next, _, from, to) = periods[(i + 1) % periods.len()];
            if contains(next, a, b) {
                return Err(Error::invalid(format!(
                    "时段 {from}–{to} 与 {start}–{end} 重叠"
                )));
            }
        }
    }
    Ok(())
}

struct Step {
    id: String,
    due: Local,
    expires: Local,
}

#[derive(Default)]
pub(super) struct Schedule {
    cron: Cron,
    next: Option<Local>,
    fee_preheat: Option<Local>,
    step: Option<Step>,
    refresh: bool,
}

enum Action {
    Master(Local, Option<Local>),
    Supplement(Local, String),
    PreheatFees,
    Refresh,
}

impl Schedule {
    pub fn invalidate_pending(&mut self) {
        self.refresh |= self.step.is_some();
    }
    fn deadline(&self) -> Option<Local> {
        [
            self.next,
            self.fee_preheat,
            self.step.as_ref().map(|s| s.due.min(s.expires)),
        ]
        .into_iter()
        .flatten()
        .min()
    }
    fn due(&mut self, now: Local) -> Option<Action> {
        if self.refresh || self.step.as_ref().is_some_and(|s| s.expires <= now) {
            return Some(Action::Refresh);
        }
        if let Some(first) = self.next.filter(|t| *t <= now) {
            let point = self.cron.latest(now).unwrap_or(first);
            return Some(Action::Master(point, self.cron.next(point, true)));
        }
        if let Some(step) = self.step.as_ref().filter(|s| s.due <= now) {
            self.refresh = true;
            return Some(Action::Supplement(step.due, step.id.clone()));
        }
        if self.fee_preheat.is_some_and(|p| p <= now) {
            self.fee_preheat = Some(next_fee_preheat(now));
            return Some(Action::PreheatFees);
        }
        None
    }
}

const PREPARE: u16 = 30;
const OPENS: [u16; 2] = [MARKET_WINDOWS[0].0, NIGHT.0];

fn next_fee_preheat(now: Local) -> Local {
    let day = midnight(now);
    OPENS
        .into_iter()
        .chain([OPENS[0] + 1440])
        .map(|m| day + Duration::minutes(i64::from(m - PREPARE)))
        .find(|t| *t > now)
        .unwrap()
}

fn effective(config: &Value, schedule: MarketSchedule) -> Result<Cron> {
    let mut cron = Cron::parse(config["cron_expr"].as_str().unwrap_or_default())?;
    if cron.scheduled() && schedule == MarketSchedule::CnStock {
        cron.stock_sessions(&config["broker_options"]["gm"])?;
    }
    Ok(cron)
}

// 基础点和每次补发都必须早于下一基础点及本场收盘。
fn plan_steps(
    point: Local,
    next: Option<Local>,
    close: Option<Local>,
    count: i64,
    interval: i64,
) -> (Local, impl Iterator<Item = Local>) {
    let expires = next
        .into_iter()
        .chain(close)
        .min()
        .unwrap_or_else(|| point + Duration::days(1));
    let times = (0..=count)
        .map(move |i| point + Duration::minutes(i * interval))
        .take_while(move |&at| at < expires);
    (expires, times)
}

impl Account {
    /// 仍持有执行槽时消费已到期的普通基础点，不能生成补发组。
    pub(super) fn skip_busy_schedule(&self) -> Result<()> {
        let now = self.clock.shanghai();
        let mut state = self.schedule.lock().unwrap();
        while let Some(point) = state.next.filter(|t| *t <= now) {
            let (calendar, label) = self
                .market_schedule
                .calendar()
                .unwrap_or(("unrestricted", "全天"));
            db::record_schedule_skip(
                &self.path,
                &json!({
                    "account_id": self.account_id, "broker_type": self.plugin.id(),
                    "triggered_at": iso(point), "calendar_id": calendar,
                    "calendar_day": point.date_naive().to_string(), "calendar_label": label,
                    "reason_code": "BUSY"
                }),
            )?;
            state.next = state.cron.next(point, true);
            self.watch.notify(Topic::Schedule);
        }
        Ok(())
    }

    pub(super) fn configure(&self) -> Result<()> {
        let now = self.clock.shanghai();
        let config = self.config.lock().unwrap();
        let enabled = config["is_started"] == true;
        if enabled && self.plugin.manifest["signal"] == true {
            self.mark_pending
                .store(true, std::sync::atomic::Ordering::Release);
        }
        let cron = if enabled
            && config["decision"]["mode"] != "strategy"
            && !config["portfolio_id"].is_null()
        {
            effective(&config, self.market_schedule)?
        } else {
            Cron::default()
        };
        let mut state = self.schedule.lock().unwrap();
        if state.cron != cron {
            state.next = cron.next(now, false);
        }
        state.fee_preheat = (enabled
            && self.market_schedule == MarketSchedule::CnFutures
            && self.plugin.manifest["settlement_queries"] == true)
            .then(|| next_fee_preheat(now));
        state.step = None;
        state.refresh = !config["supplement"].is_null() && cron.scheduled();
        state.cron = cron;
        self.watch.notify(Topic::Schedule);
        self.wake();
        Ok(())
    }

    pub(super) fn stop_schedule(&self, at: Option<&str>) {
        let mut config = self.config.lock().unwrap();
        config["is_started"] = json!(false);
        if let Some(time) = at {
            config["updated_at"] = json!(time);
        }
        drop(config);
        self.residents.disarm();
        *self.schedule.lock().unwrap() = Schedule::default();
        self.watch.notify(Topic::Schedule);
        self.wake();
    }

    pub(crate) fn schedule_frame(&self) -> pb::AccountSchedule {
        let started = self.config.lock().unwrap()["is_started"] == true;
        let state = self.schedule.lock().unwrap();
        pb::AccountSchedule {
            is_started: started,
            is_scheduled: state.cron.scheduled(),
            next_run_time: state.next.map(iso),
        }
    }

    pub(super) fn schedule_idle(&self) -> bool {
        let state = self.schedule.lock().unwrap();
        self.idle()
            && self.slot.try_lock().is_ok()
            && !state.refresh
            && state.step.is_none()
            && state
                .deadline()
                .is_none_or(|t| t > self.clock.shanghai() + Duration::minutes(1))
    }

    pub(super) async fn schedule(self: Arc<Self>) {
        while self.active() {
            if !self.idle() {
                self.timer.notified().await;
                continue;
            }
            let at = {
                let schedule = self.schedule.lock().unwrap();
                if schedule.refresh {
                    Some(self.clock.time_us())
                } else {
                    schedule.deadline().map(|t| t.timestamp_micros())
                }
            };
            let Some(at) = at else {
                self.timer.notified().await;
                continue;
            };
            tokio::select! {
                _=self.timer.notified()=>continue,
                _=self.clock.wait_until(at)=>(),
            }
            let slot = self.slot.clone().lock_owned().await;
            if !self.idle() {
                continue;
            }
            let pending = self.admission.clone().lock_owned().await;
            if !self.idle() {
                continue;
            }
            let op = super::trace::Operation::start(self.account_id, "schedule");
            if let Err(e) = op
                .scope(self.blocking(move |account| account.dispatch((slot, pending))))
                .await
            {
                op.run(|| {
                    // @trace 账户排程失败，稍后重试
                    trace!(e.code)
                });
                let delay = self.clock.monotonic() + 5.;
                tokio::select! {
                    _=self.timer.notified()=>(),
                    _=self.clock.wait_deadline(delay)=>(),
                }
            }
        }
    }

    fn dispatch(self: &Arc<Self>, permits: (Permit, Permit)) -> Result<()> {
        let now = self.clock.shanghai();
        let action = self.schedule.lock().unwrap().due(now);
        match action {
            Some(Action::Refresh) => {
                // @trace 定时刷新账户
                trace!();
                self.refresh_step()
            }
            Some(Action::PreheatFees) => {
                // @trace 开始准备费率
                trace!();
                let Some(open) = OPENS
                    .into_iter()
                    .find(|&m| (m - PREPARE..m).contains(&time(now)))
                else {
                    return Ok(());
                };
                let start = midnight(now) + Duration::minutes(i64::from(open));
                if self.ready()?
                    && now <= start - Duration::minutes(3)
                    && self.market(start, false).allows(start)
                {
                    self.preheat_fees()?;
                }
                Ok(())
            }
            Some(Action::Master(point, next)) => {
                // @trace 检查主排程执行条件
                trace!();
                let market = self.scheduled_market(point, now)?;
                let supplement =
                    market.is_some() && !self.config.lock().unwrap()["supplement"].is_null();
                if let Some(market) = market {
                    let step = if supplement {
                        self.create_group(point, next, market.closes)?
                    } else {
                        None
                    };
                    if let Some(step) = step.or_else(|| (!supplement).then(String::new)) {
                        self.scheduled_accept(
                            permits,
                            point,
                            market,
                            (!step.is_empty()).then_some(step),
                        )?;
                    }
                }
                let mut schedule = self.schedule.lock().unwrap();
                if schedule.next.is_some_and(|t| t <= point) {
                    schedule.next = next;
                    schedule.refresh |= supplement;
                    self.watch.notify(Topic::Schedule);
                }
                Ok(())
            }
            Some(Action::Supplement(point, step)) => {
                // @trace 检查补单执行条件
                trace!();
                if let Some(market) = self.scheduled_market(point, now)? {
                    self.scheduled_accept(permits, point, market, Some(step))?;
                } else {
                    self.cancel_groups("schedule_interrupted", Some(&step))?;
                }
                Ok(())
            }
            None => Ok(()),
        }
    }

    fn scheduled_accept(
        self: &Arc<Self>,
        permits: (Permit, Permit),
        point: Local,
        market: MarketSession,
        step: Option<String>,
    ) -> Result<()> {
        let command = step.clone().unwrap_or_else(|| {
            Uuid::new_v5(
                &Uuid::NAMESPACE_URL,
                format!("axile:{}:{}", self.account_id, iso(point)).as_bytes(),
            )
            .simple()
            .to_string()
        });
        match self.accept(Command::scheduled(command, step), Ok(permits), Some(market)) {
            Ok(_) => Ok(()),
            Err(error) if error.code == tonic::Code::Aborted => Ok(()),
            Err(error) => Err(error),
        }
    }

    fn scheduled_market(&self, point: Local, now: Local) -> Result<Option<MarketSession>> {
        let market = self.market(point, false);
        if market.allows(now) {
            return Ok(Some(market));
        }
        let (calendar_id, label) = market.schedule.calendar().unwrap();
        db::record_schedule_skip(
            &self.path,
            &json!({"account_id":self.account_id,"broker_type":self.plugin.id(),
            "triggered_at":iso(point),"calendar_id":calendar_id,"calendar_day":market.day.to_string(),
            "calendar_label":label,"reason_code":market.reason}),
        )?;
        Ok(None)
    }

    fn refresh_step(&self) -> Result<()> {
        let groups = db::recover_supplements(
            &self.path,
            &json!({"account_id":self.account_id,"now":iso(self.clock.shanghai())}),
        )?;
        let mut step = None;
        if let Some(group) = groups
            .as_array()
            .unwrap()
            .iter()
            .rev()
            .find(|g| !g["steps"][0].is_null())
        {
            let row = &group["steps"][0];
            let stamp = |v: &Value| {
                axile_storage::parse_time_us(v.as_str().unwrap())
                    .map(local)
                    .map_err(Error::invalid)
            };
            step = Some(Step {
                id: row["id"].as_str().unwrap().into(),
                due: stamp(&row["scheduled_at"])?,
                expires: stamp(&group["group"]["expires_at"])?,
            });
        }
        let mut state = self.schedule.lock().unwrap();
        state.step = step;
        state.refresh = false;
        Ok(())
    }

    fn create_group(
        &self,
        point: Local,
        next: Option<Local>,
        close: Option<Local>,
    ) -> Result<Option<String>> {
        let config = self.config.lock().unwrap();
        let supplement = &config["supplement"];
        let count = supplement["count"].as_i64().unwrap();
        let interval = supplement["interval_minutes"].as_i64().unwrap();
        let fingerprint = db::fingerprint(
            &json!({"schedule":{"cron_expr":config["cron_expr"],"supplement":supplement,
            "broker_options":config["broker_options"]},"broker_type":self.plugin.id(),"portfolio_id":config["portfolio_id"]}),
        )?;
        drop(config);
        let (expires, planned) = plan_steps(point, next, close, count, interval);
        let key = id();
        let steps: Vec<_> = planned.enumerate()
            .map(|(index,at)|json!({"id":id(),"group_id":key,"index":index,"scheduled_at":iso(at)})).collect();
        let group = json!({"id":key,"fingerprint":fingerprint,"base_scheduled_at":iso(point),
            "expires_at":iso(expires),"configured_count":count,"effective_count":steps.len()-1});
        let result = db::create_group(
            &self.path,
            &json!({"account_id":self.account_id,"group":group,"steps":steps}),
        )?;
        Ok(result["steps"][0]["id"].as_str().map(String::from))
    }

    pub(super) fn cancel_groups(&self, reason: &str, step: Option<&str>) -> Result<bool> {
        Ok(db::cancel_groups(
            &self.path,
            &json!({"account_id":self.account_id,"reason":reason,"pending_step":step,
            "now":iso(self.clock.shanghai())}),
        )? == true)
    }

    pub(super) fn select_algorithm(&self, config: &Value) -> Result<Value> {
        let now = self.clock.shanghai();
        let select = |profile: &Value| -> Result<(Value, Value)> {
            for rule in profile["algorithm_schedule"]
                .as_array()
                .into_iter()
                .flatten()
            {
                let start = rule["start"].as_str().unwrap();
                let end = rule["end"].as_str().unwrap();
                if contains(time(now), minute(start)?, minute(end)?) {
                    return Ok((rule["algorithm"].clone(), json!({"start":start,"end":end})));
                }
            }
            Ok((
                profile["algorithm"].clone(),
                json!({"start":null,"end":null}),
            ))
        };
        let (algorithm, mut period) = select(config)?;
        period["selected_at"] = json!(iso(now));
        period["timezone"] = json!("Asia/Shanghai");
        let mut products = json!({});
        for (key, profile) in config["product_algorithms"]
            .as_object()
            .into_iter()
            .flatten()
        {
            let (mut algorithm, selected) = select(profile)?;
            if algorithm["params"].is_null() {
                algorithm["params"] = json!({});
            }
            products[key] = algorithm;
            period["product_algorithms"][key] = selected;
        }
        Ok(
            json!({"algorithm":algorithm,"product_algorithms":products,"algorithm_selection":period}),
        )
    }
}
