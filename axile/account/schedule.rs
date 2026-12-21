//! 调度只保留一个到期点。交易结束后重新读取时钟，过期的点合并到最近一次。
mod cron;
mod market;
use super::{
    clock::{iso, local, Local},
    db,
    execution::Command,
    id, pb, Account, Error, Permit, Result, Topic,
};
use chrono::Duration;
pub(super) use cron::Cron;
use market::{contains, midnight, minute, time, SPECIAL};
pub(super) use market::{Calendar, Market};
use serde_json::{json, Value};
use std::sync::Arc;
use uuid::Uuid;

struct Step {
    id: String,
    due: Local,
    expires: Local,
}

#[derive(Default)]
pub(super) struct Schedule {
    expression: String,
    cron: Cron,
    next: Option<Local>,
    prepare: Option<Local>,
    step: Option<Step>,
    refresh: bool,
}

enum Action {
    Master(Local, Option<Local>),
    Supplement(Local, String),
    Prepare,
    Refresh,
}

impl Schedule {
    pub fn invalidate_pending(&mut self) {
        self.refresh |= self.step.is_some();
    }
    fn deadline(&self) -> Option<Local> {
        [
            self.next,
            self.prepare,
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
        if self.prepare.is_some_and(|p| p <= now) {
            self.prepare = Some(next_prepare(now));
            return Some(Action::Prepare);
        }
        None
    }
}

fn next_prepare(now: Local) -> Local {
    let day = midnight(now);
    [510, 1230, 1950]
        .into_iter()
        .map(|m| day + Duration::minutes(m))
        .find(|t| *t > now)
        .unwrap()
}

fn effective(config: &Value, broker: &str, stock: bool) -> Result<String> {
    let mut text = config["cron_expr"]
        .as_str()
        .unwrap_or_default()
        .trim()
        .to_owned();
    if text.is_empty() || config["is_started"] != true || config["portfolio_id"].is_null() {
        return Ok(String::new());
    }
    if stock {
        for (name, start, _) in SPECIAL {
            let session = &config["broker_options"][broker][name];
            if session["enabled"] == true {
                let at = session["time"]
                    .as_str()
                    .map(minute)
                    .transpose()?
                    .unwrap_or(start);
                text.push_str(&format!("|{} {} * * *", at % 60, at / 60));
            }
        }
    }
    Ok(text)
}

impl Account {
    pub(super) fn configure(&self) -> Result<()> {
        let now = self.clock.shanghai();
        let config = self.config.lock().unwrap();
        let enabled = config["is_started"] == true;
        let broker = self.market_broker(&config)?;
        let expression = effective(&config, &broker, self.settings["brokers"][&broker]["session"] == "cn_stock")?;
        let cron = Cron::parse(&expression)?;
        let mut state = self.schedule.lock().unwrap();
        if state.expression != expression {
            state.next = cron.next(now, false);
        }
        state.expression = expression;
        state.prepare = (enabled && self.descriptor()["session"] == "cn_futures")
            .then(|| next_prepare(now));
        state.step = None;
        state.refresh = !config["supplement"].is_null() && cron.scheduled();
        state.cron = cron;
        self.catalog.enabled(enabled);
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
        *self.schedule.lock().unwrap() = Schedule::default();
        self.catalog.enabled(false);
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
            if let Err(e) = self
                .blocking(move |account| account.dispatch((slot, pending)))
                .await
            {
                eprintln!("账户排程失败 {e:?}");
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
            Some(Action::Refresh) => self.refresh_step(),
            Some(Action::Prepare) => {
                let since = match time(now) {
                    510..=537 => 540,
                    1230..=1257 => 1260,
                    _ => return Ok(()),
                };
                let start = midnight(now) + Duration::minutes(since);
                if self.ready()?
                    && now <= start - Duration::minutes(3)
                    && self.market(start, false)?.allows(start)
                {
                    self.catalog.preheat(format!("{}:{}", start.date_naive(), if since == 540 {"day"} else {"night"}));
                    if self.descriptor()["settlement_queries"] == true {
                        self.preheat_fees()?;
                    }
                }
                Ok(())
            }
            Some(Action::Master(point, next)) => {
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
        market: Market,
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

    fn scheduled_market(&self, point: Local, now: Local) -> Result<Option<Market>> {
        let market = self.market(point, false)?;
        if market.allows(now) {
            return Ok(Some(market));
        }
        db::record_schedule_skip(
            &self.path,
            &json!({"account_id":self.account_id,"broker_type":market.broker,
            "triggered_at":iso(point),"calendar_id":market.calendar,"calendar_day":market.day.to_string(),
            "calendar_label":market.label,"reason_code":if market.status=="unavailable" {"CALENDAR.UNAVAILABLE"}else{market.reason}}),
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
            "broker_options":config["broker_options"]},"broker_type":self.broker_type,"portfolio_id":config["portfolio_id"]}),
        )?;
        drop(config);
        let expires = next
            .into_iter()
            .chain(close)
            .min()
            .unwrap_or(point + Duration::days(1));
        let key = id();
        let steps:Vec<_>=(0..=count).map(|index|(index,point+Duration::minutes(index*interval)))
            .take_while(|(_,at)|*at<expires)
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
