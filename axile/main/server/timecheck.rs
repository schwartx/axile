//! 时间诊断只比对主机与参考源，不修改时钟。单个任务串行保存配置和采样结果。
mod ntp;

use super::{App, Error, Result};
use crate::runtime::{
    clock::{iso, local, Local},
    schedule::Cron,
};
use crate::supervisor::now_us;
use crate::supervisor::server::params::Input;
use axile_storage::server::{
    time_check_claim, time_check_persist, time_check_save, time_check_start,
};
use axum::{
    extract::State,
    http::StatusCode,
    routing::{get, post, put},
    Json, Router,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{net::IpAddr, sync::OnceLock, time::Duration};
use tokio::{
    sync::{mpsc, oneshot, watch},
    task::{JoinHandle, JoinSet},
    time::{sleep, Instant},
};
use uuid::Uuid;

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
enum Source {
    Aliyun,
    Tencent,
    Tuna,
    Custom,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
struct Settings {
    version: i64,
    source: Source,
    custom_host: String,
    custom_port: u16,
    threshold_ms: u32,
    enabled: bool,
    cron_expr: String,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            version: 0,
            source: Source::Aliyun,
            custom_host: String::new(),
            custom_port: 123,
            threshold_ms: 500,
            enabled: false,
            cron_expr: "0 * * * *".into(),
        }
    }
}

fn parse_cron(text: &str) -> Result<Cron> {
    let cron = Cron::parse(text).map_err(|e| Error::invalid(e.message))?;
    if !cron.scheduled() {
        return Err(Error::invalid("请设置有效的检查排程"));
    }
    Ok(cron)
}

fn valid_hostname(host: &str) -> bool {
    host.len() <= 253
        && host.trim_end_matches('.').split('.').all(|label| {
            (1..=63).contains(&label.len())
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'-')
        })
}

impl Settings {
    fn validate(&mut self) -> Result<Cron> {
        if self.version < 0
            || self.custom_port == 0
            || !(1..=86_400_000).contains(&self.threshold_ms)
        {
            return Err(Error::invalid("检查设置版本、端口或偏差阈值超出范围"));
        }
        self.custom_host = self.custom_host.trim().to_owned();
        let host = &self.custom_host;
        if !host.is_empty() && host.parse::<IpAddr>().is_err() && !valid_hostname(host) {
            return Err(Error::invalid("自定义服务器必须是域名或 IP 地址"));
        }
        if matches!(self.source, Source::Custom) && host.is_empty() {
            return Err(Error::invalid("请输入自定义时间服务器"));
        }
        let schedule = parse_cron(&self.cron_expr)?;
        Ok(if self.enabled {
            schedule
        } else {
            Cron::default()
        })
    }

    fn endpoint(&self) -> (&str, u16) {
        match self.source {
            Source::Aliyun => ("ntp.aliyun.com", 123),
            Source::Tencent => ("ntp.tencent.com", 123),
            Source::Tuna => ("ntp.tuna.tsinghua.edu.cn", 123),
            Source::Custom => (&self.custom_host, self.custom_port),
        }
    }

    fn data(&self) -> Value {
        let mut settings = json!(self);
        settings.as_object_mut().unwrap().remove("version");
        settings
    }
}

enum Command {
    Save(Settings, Cron),
    Run,
}
type Request = (Command, oneshot::Sender<Result<Value>>);

#[derive(Default)]
pub(super) struct TimeCheck {
    commands: OnceLock<mpsc::Sender<Request>>,
    latest: watch::Sender<Value>,
}

fn unavailable() -> Error {
    Error::new(503, "时间检查服务尚未就绪")
}

impl TimeCheck {
    pub(super) fn subscribe(&self) -> watch::Receiver<Value> {
        self.latest.subscribe()
    }

    fn snapshot(&self) -> Result<Value> {
        let envelope = self.latest.borrow();
        envelope.get("data").cloned().ok_or_else(unavailable)
    }

    async fn submit(&self, cmd: Command) -> Result<Value> {
        let (tx, rx) = oneshot::channel();
        self.commands
            .get()
            .ok_or_else(unavailable)?
            .send((cmd, tx))
            .await
            .map_err(|_| unavailable())?;
        rx.await.map_err(|_| unavailable())?
    }
}

struct Monitor {
    id: String,
    version: u64,
    settings: Settings,
    state: Value,
    schedule: Cron,
    next: Option<Local>,
    probe: JoinSet<(Settings, Value)>,
    last_warning: Option<(Vec<String>, Instant)>,
}

pub(super) async fn start(app: &App) -> Result<JoinHandle<()>> {
    let mut restored = app
        .operation(
            time_check_start,
            json!({
                "settings":Settings::default().data(), "checked_at":iso(local(now_us())),
            }),
        )
        .await?;
    let mut settings: Settings = serde_json::from_value(restored["settings"].take())?;
    let schedule = settings.validate()?;
    let mut monitor = Monitor {
        id: Uuid::new_v4().to_string(),
        version: 0,
        settings,
        state: restored["state"].take(),
        next: schedule.next(local(now_us()), false),
        schedule,
        probe: JoinSet::new(),
        last_warning: None,
    };
    let mut first_run = false;
    if app.config["time_check_first_run"] == true && monitor.state["first_claimed"] != true {
        let mut claim = app.operation(time_check_claim, json!({})).await?;
        monitor.state = claim["state"].take();
        first_run = claim["claimed"] == true;
    }
    monitor.publish(app);
    if first_run {
        monitor.begin(app, "first").await?;
    }
    let (tx, rx) = mpsc::channel(16);
    app.time
        .commands
        .set(tx)
        .map_err(|_| Error::internal("时间检查服务已经启动"))?;
    Ok(tokio::spawn(monitor.serve(app.clone(), rx)))
}

impl Monitor {
    fn publish(&mut self, app: &App) {
        let status = if self.state["alerts"]
            .as_object()
            .is_some_and(|a| !a.is_empty())
        {
            "warning"
        } else if self.settings.enabled {
            "enabled"
        } else {
            "disabled"
        };
        let snapshot = json!({
            "stream_id": self.id, "version": self.version, "ready": true,
            "settings": self.settings, "state": self.state, "status": status,
            "next_run_at": self.next.map(iso),
        });
        app.time.latest.send_replace(json!({
            "stream_id":self.id, "version":self.version, "data":snapshot
        }));
        self.version += 1;
    }

    async fn save(&mut self, app: &App, mut settings: Settings, schedule: Cron) -> Result<()> {
        if self.settings.version != settings.version
            || app
                .operation(
                    time_check_save,
                    json!({"version": settings.version, "settings": settings.data()}),
                )
                .await?
                != true
        {
            return Err(Error::new(409, "设置已被其他窗口更新，请重新读取"));
        }
        settings.version += 1;
        self.settings = settings;
        self.schedule = schedule;
        self.next = self.schedule.next(local(now_us()), false);
        self.publish(app);
        Ok(())
    }

    async fn begin(&mut self, app: &App, reason: &str) -> Result<()> {
        if !self.probe.is_empty() {
            return Ok(());
        }
        let mut state = self.state.clone();
        state["running"] = json!(true);
        state["trigger"] = json!(reason);
        state["started_at"] = json!(iso(local(now_us())));
        app.operation(time_check_persist, json!({"state":state}))
            .await?;
        self.state = state;
        let settings = self.settings.clone();
        self.probe.spawn(async move {
            let (host, port) = settings.endpoint();
            let sample = ntp::probe(host, port).await;
            (settings, sample)
        });
        self.publish(app);
        Ok(())
    }

    fn record(&mut self, settings: Settings, mut ntp: Value) {
        let finished = iso(local(now_us()));
        let (host, port) = settings.endpoint();
        self.state["result"] = json!({
            "finished_at": finished, "trigger": self.state["trigger"], "settings": settings,
            "host": host, "port": port, "ntp": ntp,
        });
        let alerts = self.state["alerts"].as_object_mut().unwrap();
        alerts.remove("interrupted");
        if let Some(offset) = ntp["offset_ms"].as_f64() {
            alerts.remove("reference");
            if offset.abs() > f64::from(settings.threshold_ms) {
                alerts.insert(
                    "offset".into(),
                    json!({
                        "message": "系统时间偏差超限", "checked_at": finished,
                        "offset_ms": offset, "threshold_ms":settings.threshold_ms,
                    }),
                );
            } else {
                alerts.remove("offset");
            }
            ntp["host"] = json!(host);
            ntp["checked_at"] = json!(finished);
            self.state["last_success"] = ntp;
        } else {
            // 探测失败不能证明上一次偏差告警已恢复。
            alerts.insert(
                "reference".into(),
                json!({"checked_at":finished, "message":ntp["error"]}),
            );
        }
    }

    async fn finish(
        &mut self,
        app: &App,
        sample: std::result::Result<(Settings, Value), tokio::task::JoinError>,
    ) {
        self.state["running"] = json!(false);
        let result = match sample {
            Ok((settings, ntp)) => {
                self.record(settings, ntp);
                app.operation(time_check_persist, json!({"state":self.state}))
                    .await
            }
            Err(error) => Err(Error::from(error)),
        };
        if let Err(error) = result {
            log("ERROR", "时间检查失败", &error.1);
            self.state["alerts"]["interrupted"] =
                json!({"message":"检查异常中断，请重新检查", "checked_at":iso(local(now_us()))});
            if let Err(error) = app
                .operation(time_check_persist, json!({"state":self.state}))
                .await
            {
                log("ERROR", "时间检查中断状态保存失败", &error.1);
            }
        } else {
            log("INFO", "系统时间检查完成", &self.state["result"]);
        }
        self.publish(app);
        let alerts = &self.state["alerts"];
        let mut signature = alerts
            .as_object()
            .unwrap()
            .iter()
            .map(|(key, data)| format!("{}:{}", key, data["message"]))
            .collect::<Vec<_>>();
        signature.sort_unstable();
        if signature.is_empty() {
            if self.last_warning.take().is_some() {
                log("INFO", "系统时间检查告警已恢复", alerts);
            }
        } else if self.last_warning.as_ref().is_none_or(|(last, at)| {
            *last != signature || at.elapsed() >= Duration::from_secs(3600)
        }) {
            log("WARNING", "系统时间检查告警", alerts);
            self.last_warning = Some((signature, Instant::now()));
        }
    }

    async fn tick(&mut self, app: &App) {
        let now = local(now_us());
        if self.next.is_none_or(|point| now < point) {
            return;
        }
        self.next = self.schedule.next(now, true);
        // 只执行最近一秒内的到期点，时钟跳变后不补发旧检查。
        let due = self
            .schedule
            .latest(now)
            .is_some_and(|at| now - at <= chrono::Duration::seconds(1));
        if due && self.probe.is_empty() {
            match self.begin(app, "automatic").await {
                Ok(()) => return,
                Err(error) => log("ERROR", "时间检查调度失败", &error.1),
            }
        }
        self.publish(app);
    }

    async fn serve(mut self, app: App, mut commands: mpsc::Receiver<Request>) {
        loop {
            tokio::select! {
                _ = app.stop.cancelled() => break,
                Some((cmd, reply)) = commands.recv() => {
                    let result = match cmd {
                        Command::Run => self.begin(&app, "manual").await,
                        Command::Save(settings, schedule) => self.save(&app, settings, schedule).await,
                    };
                    let _ = reply.send(result.and_then(|_| app.time.snapshot()));
                }
                Some(sample) = self.probe.join_next() => self.finish(&app, sample).await,
                _ = wait_until(self.next) => self.tick(&app).await,
            }
        }
        self.probe.shutdown().await;
    }
}

async fn wait_until(point: Option<Local>) {
    if let Some(at) = point {
        sleep((at - local(now_us())).to_std().unwrap_or_default()).await;
    } else {
        std::future::pending::<()>().await;
    }
}

fn log(level: &str, message: &str, data: &Value) {
    axile_storage::logging::emit_json(
        &json!({
            "level":level, "template":message, "fields":["data"], "args":[data],
            "metadata":{"component":"时间检查"}
        })
        .to_string(),
    );
}

pub(super) fn routes() -> Router<App> {
    Router::new()
        .route("/system/time-check", get(status))
        .route("/system/time-check/settings", put(save))
        .route("/system/time-check/run", post(run))
        .route("/system/time-check/schedule-preview", post(preview))
}

async fn status(State(app): State<App>) -> Result<Json<Value>> {
    app.time.snapshot().map(Json)
}

async fn save(State(app): State<App>, Input(mut settings): Input<Settings>) -> Result<Json<Value>> {
    let cron = settings.validate()?;
    app.time
        .submit(Command::Save(settings, cron))
        .await
        .map(Json)
}

async fn run(State(app): State<App>) -> Result<(StatusCode, Json<Value>)> {
    Ok((
        StatusCode::ACCEPTED,
        Json(app.time.submit(Command::Run).await?),
    ))
}

#[derive(Deserialize)]
struct Preview {
    cron_expr: String,
}

async fn preview(Input(request): Input<Preview>) -> Result<Json<Value>> {
    if request.cron_expr.chars().count() > 10_000 {
        return Err(Error::invalid("排程长度不能超过 10000 字符"));
    }
    let cron = parse_cron(&request.cron_expr)?;
    let mut next = cron.next(local(now_us()), false);
    let mut times = Vec::new();
    while let Some(point) = next {
        times.push(iso(point));
        if times.len() == 5 {
            break;
        }
        next = cron.next(point, true);
    }
    Ok(Json(json!({"timezone":"Asia/Shanghai","times":times})))
}
