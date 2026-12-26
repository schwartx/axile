//! 登录、同代核对、断线冷却和恢复。SDK 观察不能直接把失效的账本重新置为就绪。
use super::{broker::BrokerState, db, id, pb, Account, Broker, Error, Result, Topic};
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::{atomic::Ordering, Arc};

const COOLDOWN: f64 = 30.;

#[derive(Default)]
pub(super) struct Connection {
    revision: Option<u64>,
    failure: Option<Error>,
    retry: f64,
    cooldown: f64,
    sequence: u64,
    latest: Value,
    session: Value,
    progress: Value,
    success: Option<String>,
    last_failure: Value,
}

impl Connection {
    fn status(&self) -> &str {
        self.session["status"].as_str().unwrap_or("uninitialized")
    }
    fn reconcile(&self) -> bool {
        matches!(self.status(), "error" | "recovering")
    }
}

fn redact(step: &mut Value) {
    if !step["error"].is_null() {
        step["error"] =
            json!({"reason_code":step["error"]["reason_code"],"message":"连接步骤失败"});
    }
}

pub fn connection_checks(settlement_queries: bool) -> &'static [(&'static str, &'static str)] {
    const CHECKS: &[(&str, &str)] = &[
        ("account_assets", "核对账户资产"),
        ("pending_orders", "核对未完成委托"),
        ("ready", "账户就绪"),
    ];
    if settlement_queries {
        &CHECKS[2..]
    } else {
        CHECKS
    }
}

impl Account {
    fn begin_progress(&self, recovery: bool) {
        let mut steps = if recovery {
            Vec::new()
        } else {
            self.plugin.descriptor()["connection_steps"]
                .as_array()
                .cloned()
                .unwrap_or_default()
        };
        for (id, label) in connection_checks(false) {
            steps.push(json!({"id":id,"label":label}));
        }
        for step in &mut steps {
            step["status"] = json!("pending");
        }
        let mut state = self.connection.lock().unwrap();
        state.progress = json!({"broker_type":self.plugin.id(),"run_id":id(),"status":"running","created_at":self.clock.now(),
            "purpose":if recovery{"recovery"}else{"connect"},"steps":steps});
        state.sequence += 1;
        self.notify(Topic::Connection);
    }

    pub(super) fn progress_step(&self, id: &str, status: &str, details: &Value) {
        let mut state = self.connection.lock().unwrap();
        if state.progress["status"] != "running" {
            return;
        }
        let Some(step) = state.progress["steps"]
            .as_array_mut()
            .and_then(|steps| steps.iter_mut().find(|s| s["id"] == id))
        else {
            return;
        };
        if step["started_at"].is_null() {
            step["started_at"] = json!(self.clock.now());
        }
        if status != "running" {
            step["finished_at"] = json!(self.clock.now());
        }
        step["status"] = json!(status);
        if !details.is_null() {
            step["details"] = details.clone();
        }
        state.sequence += 1;
        self.notify(Topic::Connection);
    }

    fn finish_progress(&self, issue: Option<&Error>) {
        let mut state = self.connection.lock().unwrap();
        let progress = &mut state.progress;
        let time = self.clock.now();
        let error=issue.map(|e|json!({"message":e.message,"reason_code":e.reason().unwrap_or("CONNECTION.FAILED")}));
        let mut failed = false;
        for step in progress["steps"].as_array_mut().unwrap() {
            if step["status"] == "passed" {
                continue;
            }
            if step["id"] == "ready" && issue.is_none() {
                step["status"] = json!("passed");
            } else if issue.is_some() && !failed {
                failed = true;
                step["status"] = json!("failed");
                step["error"] = json!(error);
            } else {
                step["status"] = json!("skipped");
            }
            step["finished_at"] = json!(time);
        }
        progress["status"] = json!(if issue.is_some() {
            "failed"
        } else {
            "succeeded"
        });
        progress["finished_at"] = json!(time);
        progress["error"] = json!(error);
        state.sequence += 1;
        self.notify(Topic::Connection);
    }

    pub fn session_changed(&self) {
        self.notify(Topic::Connection);
        self.notify(Topic::Recording);
        self.orders_changed();
        self.maintenance.notify_one();
    }

    pub fn observe(&self, observation: Value) {
        let mut state = self.connection.lock().unwrap();
        let kind = observation["kind"].as_str().unwrap_or_default();
        if kind == "progress" {
            state.sequence += 1;
            state.progress = observation["progress"].clone();
            self.notify(Topic::Connection);
            return;
        }
        if state.latest == observation {
            return;
        }
        state.sequence += 1;
        state.latest = observation.clone();
        let status = observation["status"].as_str().unwrap_or_default();
        if kind == "session"
            || (matches!(status, "error" | "recovering")
                && matches!(state.status(), "ok" | "recovering"))
        {
            state.session = observation.clone();
        }
        if kind == "access" && status == "ok" {
            state.success = observation["observed_at"].as_str().map(String::from);
        }
        if matches!(status, "error" | "cooldown") {
            state.last_failure = observation.clone();
        }
        let reconcile = state.reconcile();
        let sequence = state.sequence;
        let mut history = json!({"last_success_at":state.success});
        if !state.last_failure.is_null() && state.last_failure["kind"] != "session" {
            let last = &state.last_failure;
            history["last_failure"] = json!({"observed_at":last["observed_at"],"message":last["message"],
                "label":last["label"],"error":last["error"],"presentation":last["presentation"]});
        }
        drop(state);
        if kind == "session" {
            let post_close =
                observation["error"]["trader_disconnected"] == true && self.after_close();
            let request = json!({"binding":{"account_id":self.account_id,"instance_id":self.instance,"config_key":self.key},
                "sequence":sequence,"observation":observation,"history":history,"post_close_trader_disconnect":post_close});
            if let Err(e) = db::connection_observe(&self.path, &request) {
                crate::runtime::trace::diagnostic(303, format_args!("账户连接观察保存失败 {e}"));
            }
        } else if status == "error" || (status == "recovering" && reconcile) {
            self.ledger
                .invalidate_orders("账户连接异常，委托状态待确认");
            if status == "error" {
                self.replay_connection(false);
            }
        }
        if kind == "session" || matches!(status, "error" | "cooldown" | "recovering") {
            self.session_changed();
        } else {
            self.notify(Topic::Connection);
            if reconcile {
                self.maintenance.notify_one();
            }
        }
    }

    fn session(&self, status: &str, message: Option<&str>, error: Option<&Error>) {
        self.replay_connection(status == "ok");
        let label = match status {
            "connecting" => Some("正在准备"),
            "recovering" => Some("正在恢复"),
            "cooldown" => Some("暂不可用"),
            "disconnected" => Some("已断开连接"),
            _ => None,
        };
        let mut details = error.map(|e| *e.details.clone()).unwrap_or_default();
        let source = details
            .get_mut("observation")
            .map(Value::take)
            .unwrap_or_default();
        if let Some(fields) = details.as_object_mut() {
            if let Some(extra) = source["error"].as_object() {
                fields.extend(extra.clone());
            }
            fields.insert("retry_after_seconds".into(), json!(COOLDOWN as i64));
        }
        self.observe(json!({"status":status,"observed_at":self.clock.now(),"kind":"session",
            "label":source["label"].as_str().or(label),"message":message,"error":details,"presentation":source["presentation"]}));
    }

    pub(super) fn connection_table(
        &self,
        request: pb::ConnectionStep,
    ) -> Result<pb::ConnectionTable> {
        let state = self.connection.lock().unwrap();
        let table = &state.progress["tables"][&request.step_id];
        if state.progress["run_id"] != request.run_id || table.is_null() {
            return Err(Error::missing("连接过程记录不存在或已被替换"));
        }
        Ok(pb::ConnectionTable::deserialize(table)?)
    }

    pub(crate) fn connection_frame(&self) -> Result<pb::Connection> {
        let broker = self.broker_state()?;
        let ready = self.ready_at(broker.as_ref());
        let market = broker
            .and_then(|s| s.market_status)
            .map(|status| pb::MarketConnection {
                status,
                sampled_at_ms: self.clock.ms(),
            });
        let state = self.connection.lock().unwrap();
        let status = state.status().to_string();
        let session = &state.session;
        let mut progress = state.progress.clone();
        if let Some(object) = progress.as_object_mut() {
            object.remove("tables");
        }
        redact(&mut progress);
        if let Some(steps) = progress.get_mut("steps").and_then(Value::as_array_mut) {
            steps.iter_mut().for_each(redact);
        }
        let presentation = session
            .get("presentation")
            .filter(|v| !v.is_null())
            .map(pb::Presentation::deserialize)
            .transpose()?;
        let session = (!session.is_null()).then(|| pb::ConnectionSession {
            status: status.clone(),
            observed_at: session["observed_at"].as_str().unwrap_or_default().into(),
            message: session["message"].as_str().map(String::from),
            label: session["label"].as_str().map(String::from),
            kind: session["kind"].as_str().unwrap_or_default().into(),
            presentation,
        });
        Ok(pb::Connection {
            ready,
            needs_reconciliation: state.reconcile(),
            sequence: state.sequence,
            sampled_at_ms: self.clock.ms(),
            trading: Some(pb::TradingConnection {
                status,
                session,
                progress: serde_json::from_value(progress)?,
            }),
            market,
            last_success_at: state.success.clone(),
            last_failure_at: state.last_failure["observed_at"].as_str().map(String::from),
        })
    }

    pub fn ready(&self) -> Result<bool> {
        Ok(self.ready_at(self.broker_state()?.as_ref()))
    }

    pub(super) fn ready_at(&self, broker: Option<&BrokerState>) -> bool {
        let Some(broker) = broker else { return false };
        if !self.active()
            || !broker.connected
            || broker.recovering
            || self.ledger.lock().error().is_some()
        {
            return false;
        }
        let state = self.connection.lock().unwrap();
        state.status() == "ok" && state.failure.is_none() && state.revision == Some(broker.revision)
    }

    fn advance_day(&self) -> Result<()> {
        let now = self.clock.shanghai();
        let day = match self.plugin.manifest["trading_day_source"].as_str() {
            Some("date") => now.format("%Y%m%d").to_string(),
            Some("calendar") => crate::runtime::schedule::trading_day(now)?,
            _ => return Ok(()),
        };
        self.trading_day(day)
    }

    pub(super) fn trading_day(&self, day: String) -> Result<()> {
        if self.ledger.trading_day(day)? {
            self.connection.lock().unwrap().revision = None;
            self.disconnect_execution("交易日切换，等待账户同步".into());
            self.risk.interrupt();
            self.session_changed();
        }
        Ok(())
    }

    fn failed(&self, error: &Error) {
        let mut state = self.connection.lock().unwrap();
        state.failure = Some(error.clone());
        state.cooldown = self.clock.monotonic() + COOLDOWN;
        drop(state);
        self.session(
            "cooldown",
            Some(
                error.details["execution_error"]
                    .as_str()
                    .unwrap_or("账户连接准备失败"),
            ),
            Some(error),
        );
    }

    fn unavailable(&self) -> Error {
        let state = self.connection.lock().unwrap();
        let remaining = (state.cooldown - self.clock.monotonic()).max(0.).ceil() as u64;
        let mut issue = Error::unavailable(if state.status() == "disconnected" {
            "账户连接已主动断开，请重新连接；当前委托状态待确认".to_string()
        } else if remaining > 0 {
            format!("账户连接恢复冷却中，{remaining} 秒后可重试；当前委托状态待确认")
        } else {
            "账户连接不可用，请重新连接；当前委托状态待确认".to_string()
        });
        if let Some(cause) = &state.failure {
            for name in ["technical_detail", "traceback"] {
                issue.details[name] = cause.details[name].clone();
            }
        }
        issue.details["retry_after"] = json!(remaining);
        issue.details["error_scope"] = json!("account_connection");
        issue
    }

    pub(super) fn require_ready(&self) -> Result<Arc<Broker>> {
        self.advance_day()?;
        let broker = self.broker()?;
        let state = broker.state()?;
        if self.ready_at(Some(&state)) {
            return Ok(broker);
        }
        if !state.connected
            && !state.recovering
            && self.connection.lock().unwrap().failure.is_none()
        {
            self.ledger
                .invalidate_orders("账户连接异常，委托状态待确认");
            self.failed(&Error::unavailable("账户交易连接已断开"));
            return Err(self.unavailable());
        }
        Err(Error::unavailable("账户尚未完成核对"))
    }

    pub(super) fn connect(&self, force: bool, login: bool) -> Result<()> {
        if login && !force {
            return Err(Error::invalid("登录交易账户需要显式连接"));
        }
        let _resources = self.resources.lock().unwrap();
        self.advance_day()?;
        let current = self.broker_state()?;
        if self.ready_at(current.as_ref()) {
            return Ok(());
        }
        if !force && self.clock.monotonic() < self.connection.lock().unwrap().cooldown {
            return Err(self.unavailable());
        }
        if current.as_ref().is_some_and(|s| s.recovering) {
            return Err(Error::unavailable("交易接口正在恢复连接"));
        }
        let connected = current.as_ref().is_some_and(|s| s.connected);
        if !connected && (current.is_some() || self.connection.lock().unwrap().failure.is_some()) {
            if !force {
                let mut e = Error::unavailable("交易会话已失效，需重建账户进程");
                e.details["code"] = json!("ACCOUNT_RESTART_REQUIRED");
                return Err(e);
            }
            self.release_session()?;
        }
        if !connected {
            self.session("connecting", None, None);
        }
        self.begin_progress(connected);
        let result = self.establish(connected, login);
        self.finish_progress(result.as_ref().err());
        if let Err(error) = &result {
            if !connected {
                let _ = self.release_session();
            }
            self.failed(error);
        }
        result
    }

    fn prepare_connection(&self, connected: bool, login: bool) -> Result<u64> {
        let broker = if connected {
            self.broker()?
        } else {
            self.open_broker(login)?
        };
        let initial = broker.state()?;
        if !initial.connected || initial.recovering {
            return Err(Error::unavailable("账户连接初始化结束，但交易通道尚未就绪"));
        }
        self.progress_step("account_assets", "running", &Value::Null);
        let ((total, available, _, currency, _, source, _), _) = broker.assets(None, false)?;
        self.progress_step(
            "account_assets",
            "passed",
            &json!({"title":"账户资产核对","rows":[
                {"key":"币种","value":currency},{"key":"总资产","value":total},
                {"key":"可用资金","value":available},{"key":"数据来源","value":source}]}),
        );
        self.progress_step("pending_orders", "running", &Value::Null);
        if !self.ledger.read(|book| book.complete()) {
            broker.refresh_orders(None, None)?;
        }
        let wallet = self.plugin.descriptor()["valuation"] == "wallet";
        if !wallet {
            broker.confirm_missing_orders(self)?;
        }
        if self.plugin.manifest["history_trades"] == true {
            for error in self.sync_activity(&broker, "", false, true)? {
                crate::runtime::trace::diagnostic(304, format_args!("账户成交补查未完成 {error}"));
            }
        }
        let current = broker.state()?;
        let (count, complete) = self.ledger.read(|book| {
            let (orders, complete) = book.open_orders();
            let reconciled = !wallet || (book.readable(None) && !book.blocked());
            (
                orders.len(),
                complete && book.error().is_none() && reconciled,
            )
        });
        if !complete
            || !current.connected
            || current.recovering
            || initial.revision != current.revision
        {
            self.ledger.invalidate_orders("委托尚未完成核对");
            return Err(Error::unavailable("订单回报通道或跨会话委托尚未核清"));
        }
        let (count, complete) = {
            let view = broker.host.read_only_orders.lock().unwrap();
            (count + view.rows.len(), complete && view.error.is_none())
        };
        self.progress_step(
            "pending_orders",
            "passed",
            &json!({"title":"委托核对","rows":[
                {"key":"委托记录数","value":count},{"key":"快照完整","value":complete}]}),
        );
        Ok(current.revision)
    }

    fn establish(&self, connected: bool, login: bool) -> Result<()> {
        self.risk
            .open(self, &id(), Some("connection_prepare"), None)?;
        let revision = self.prepare_connection(connected, login);
        self.finish_quota();
        let revision = revision?;
        let mut state = self.connection.lock().unwrap();
        if state.revision != Some(revision) {
            let mut cancellations = self.cancellations.lock().unwrap();
            *cancellations = Default::default();
            self.generation.fetch_add(1, Ordering::Release);
        }
        state.revision = Some(revision);
        state.failure = None;
        state.cooldown = 0.;
        state.retry = 0.;
        drop(state);
        self.session("ok", None, None);
        Ok(())
    }

    pub(super) fn finish_quota(&self) {
        if let Err(error) = self.risk.finish(self) {
            crate::runtime::trace::diagnostic(305, format_args!("账户额度会话提交失败 {error:?}"));
            self.stop(false);
        }
        self.maintenance.notify_one();
    }

    pub(super) fn with_query<T>(&self, call: impl FnOnce(&Broker) -> Result<T>) -> Result<T> {
        self.current()?;
        let broker = {
            let _guard = self.resources.lock().unwrap();
            let broker = self.require_ready()?;
            self.risk.open(self, &id(), Some("account_query"), None)?;
            broker
        };
        let result = call(&broker);
        let _guard = self.resources.lock().unwrap();
        self.finish_quota();
        result
    }

    fn release_session(&self) -> Result<()> {
        self.close_broker();
        self.replay_connection(false);
        self.ledger.disconnect(None, self.clock.now());
        self.connection.lock().unwrap().revision = None;
        let risk = self.risk.close(self);
        risk.inspect_err(|_| self.stop(false))
    }

    pub(super) fn disconnect(&self) -> Result<()> {
        let _guard = self.resources.lock().unwrap();
        if self.connection.lock().unwrap().status() == "disconnected" {
            return Ok(());
        }
        self.release_session()?;
        let mut state = self.connection.lock().unwrap();
        state.failure = None;
        state.retry = 0.;
        state.cooldown = 0.;
        drop(state);
        self.session("disconnected", Some("账户连接已主动断开"), None);
        Ok(())
    }

    pub(super) fn close(&self) -> Result<()> {
        let _guard = self.resources.lock().unwrap();
        let result = self.release_session();
        self.drain_replay();
        result
    }

    fn recover_connection(&self) -> Result<Option<f64>> {
        let broker = self.broker_state()?;
        let deadline = {
            let state = self.connection.lock().unwrap();
            if (broker.is_none() && state.failure.is_none()) || state.status() == "disconnected" {
                return Ok(None);
            }
            state.cooldown.max(state.retry)
        };
        if self.ready_at(broker.as_ref()) || broker.is_some_and(|s| s.recovering) {
            return Ok(None);
        }
        let now = self.clock.monotonic();
        if deadline > now {
            return Ok(Some(deadline));
        }
        if !self.ledger.lock().session.has_outstanding() {
            let delay = self.opening_delay();
            if delay > 0. {
                return Ok(Some(now + delay));
            }
        }
        self.connection.lock().unwrap().retry = now + COOLDOWN;
        self.current()?;
        match self.connect(false, false) {
            Ok(()) => Ok(None),
            Err(e) if e.reason() == Some("ACCOUNT_RESTART_REQUIRED") => {
                self.stop(false);
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }

    pub(super) async fn maintain(self: Arc<Self>) {
        while self.active() {
            self.maintenance.notified().await;
            let slot = self.slot.clone().lock_owned().await;
            if !self.active() {
                break;
            }
            let result = self
                .blocking(move |account| {
                    let _slot = slot;
                    let quota = account
                        .risk
                        .maintain(account)
                        .inspect_err(|_| account.stop(false))?;
                    let recovery = account.recover_connection()?;
                    Ok(quota.into_iter().chain(recovery).reduce(f64::min))
                })
                .await;
            let at = match result {
                Ok(Some(at)) => at,
                Ok(None) => continue,
                Err(error) => {
                    crate::runtime::trace::diagnostic(306, format_args!("账户恢复失败 {error:?}"));
                    self.clock.monotonic() + COOLDOWN
                }
            };
            tokio::select! {
                _=self.maintenance.notified()=>(),
                _=self.clock.wait_deadline(at)=>(),
            }
            self.maintenance.notify_one();
        }
    }
}
