//! 离线包与在线传送共用一个本机写入序列，只有已确认的批次允许清理。
mod pull;

use super::{App, Error, Params, Result};
use crate::supervisor::server::params::Input;
use axile_storage::server::transfer as storage;
use axum::{
    body::Body,
    extract::{DefaultBodyLimit, Multipart, Path, Request, State},
    http::{header, HeaderMap, HeaderValue},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use chrono::{DateTime, FixedOffset, SecondsFormat};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    path::PathBuf,
    sync::{Arc, OnceLock},
    time::Duration,
};
use tokio::{
    io::AsyncWriteExt,
    sync::{watch, Mutex, Notify},
    task::{spawn_blocking, JoinHandle},
};
use tower_http::services::ServeFile;

#[derive(Default)]
pub(super) struct Transfer {
    local: OnceLock<Local>,
    lock: Arc<Mutex<()>>,
    plan: watch::Sender<Arc<Plan>>,
    cleanup: Notify,
}

struct Local {
    database: String,
    root: PathBuf,
    id: String,
    algorithms: Value,
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default)]
struct Plan {
    start: Option<DateTime<FixedOffset>>,
    end: Option<DateTime<FixedOffset>>,
    source_url: String,
    every_hours: u16,
    execution_days: Option<u32>,
    replay_days: Option<u32>,
}

fn invalid_plan(message: impl std::fmt::Display) -> Error {
    Error::invalid(json!({
        "message":"请检查时间范围、来源端、定时间隔",
        "errors":[{"type":"value_error","msg":message.to_string()}]
    }))
}

impl Plan {
    fn parse(value: Value) -> Result<Self> {
        if !value.is_object() {
            return Err(invalid_plan("传送规则必须是对象"));
        }
        let plan: Self = serde_json::from_value(value).map_err(invalid_plan)?;
        if plan
            .start
            .zip(plan.end)
            .is_some_and(|(start, end)| start >= end)
        {
            return Err(invalid_plan("结束时间必须晚于开始时间"));
        }
        if plan.every_hours > 8760 || (plan.every_hours != 0 && plan.source_url.is_empty()) {
            return Err(invalid_plan("定时拉取需要来源端地址和 1–8760 小时的间隔"));
        }
        for days in [plan.execution_days, plan.replay_days]
            .into_iter()
            .flatten()
        {
            if days == 0 || i64::from(days).checked_mul(86_400_000_000).is_none() {
                return Err(invalid_plan("保留天数无效"));
            }
        }
        if !plan.source_url.is_empty() {
            let url = reqwest::Url::parse(&plan.source_url)
                .map_err(|_| invalid_plan("来源端地址无效"))?;
            if !matches!(url.scheme(), "http" | "https")
                || url.host().is_none()
                || !url.username().is_empty()
                || url.password().is_some()
                || url.port() == Some(0)
                || url.query().is_some()
                || url.fragment().is_some()
            {
                return Err(invalid_plan("来源端地址无效"));
            }
        }
        Ok(plan)
    }

    fn range(&self) -> Value {
        fn timestamp(t: DateTime<FixedOffset>) -> String {
            let precision = if t.timestamp_subsec_micros() == 0 {
                SecondsFormat::Secs
            } else {
                SecondsFormat::Micros
            };
            t.to_rfc3339_opts(precision, true)
        }
        json!({
            "start": self.start.map(timestamp), "end": self.end.map(timestamp),
            "execution_days": self.execution_days, "replay_days": self.replay_days
        })
    }
}

impl Local {
    fn open(database: String, algorithms: Value) -> Result<(Self, Plan)> {
        let root = storage::root(&database)?;
        let path = root.join("settings.json");
        if !path.exists() {
            storage::write_json(
                &path,
                &json!({"source_id": uuid::Uuid::new_v4().simple().to_string(), "plan":{}}),
            )?;
        }
        let settings = storage::read_json(&path)?;
        let id = settings["source_id"]
            .as_str()
            .ok_or_else(|| Error::invalid("缺少传送身份"))?
            .to_owned();
        storage::identity(&id)?;
        let plan = Plan::parse(settings["plan"].clone())?;
        Ok((
            Self {
                database,
                root,
                id,
                algorithms,
            },
            plan,
        ))
    }

    fn run(&self, action: &str, mut request: Value) -> Result<Value> {
        request["action"] = json!(action);
        request["source_id"] = json!(self.id);
        storage::run(&self.database, &request).map_err(|e| {
            if e.code == "TRANSFER_PACKAGE" {
                Error::new(409, e.error)
            } else {
                e.into()
            }
        })
    }

    fn package(&self, batch: &str) -> Result<PathBuf> {
        storage::identity(batch).map_err(|_| Error::invalid("无效传送批次"))?;
        let path = self.root.join("outbox").join(batch).join("data.axile");
        if storage::reject_links(&path).is_err() || !path.is_file() {
            return Err(Error::new(404, "数据包已确认、取消或不存在"));
        }
        Ok(path)
    }

    fn export(&self, plan: &Value, requester: &str) -> Result<Value> {
        let mut request = json!({"plan":plan, "algorithm_directories":self.algorithms});
        if requester.is_empty() {
            return self.run("export_package", request);
        }
        // 与旧服务 json.dumps(sort_keys=True) 的待确认批次键逐字节一致。
        let key = format!(
            r#"{{"plan": {{"end": {}, "execution_days": {}, "replay_days": {}, "start": {}}}, "requester": {}, "source_id": "{}"}}"#,
            plan["end"],
            plan["execution_days"],
            plan["replay_days"],
            plan["start"],
            json!(requester),
            self.id
        );
        request["key"] = json!(format!("{:x}", Sha256::digest(key.as_bytes())));
        let package = self.run("prepare_package", request.clone())?;
        if package["receipt"].is_null() {
            return Ok(package);
        }
        self.run(
            "acknowledge",
            json!({"receipt":package["receipt"], "plan":plan}),
        )?;
        self.run("prepare_package", request)
    }
}

impl Transfer {
    fn local(&self) -> Result<&Local> {
        self.local
            .get()
            .ok_or_else(|| Error::new(503, "传送服务尚未就绪"))
    }
}

// 将锁交给实际写入线程，浏览器断开不能让下一项传送提前开始。
async fn write<T: Send + 'static>(
    app: App,
    run: impl FnOnce(&Local) -> Result<T> + Send + 'static,
) -> Result<T> {
    let guard = app.transfer.lock.clone().lock_owned().await;
    spawn_blocking(move || {
        let _guard = guard;
        run(app.transfer.local()?)
    })
    .await?
}

pub(super) fn routes() -> Router<App> {
    Router::new()
        .route("/transfer/settings", get(settings).put(save_settings))
        .route("/transfer/identity", get(identity))
        .route("/transfer/check-source", post(pull::check_source))
        .route("/transfer/packages", post(prepare_download))
        .route("/transfer/packages/{batch}", get(download).delete(cancel))
        .route("/transfer/export", post(export))
        .route(
            "/transfer/import",
            post(import).layer(DefaultBodyLimit::max(
                usize::try_from(storage::MAX_BYTES + 1024 * 1024).unwrap_or(usize::MAX),
            )),
        )
        .route("/transfer/acknowledge", post(acknowledge))
        .route("/transfer/move", post(prepare_move))
        .route("/transfer/move/{batch}/{*name}", get(recording))
        .route("/transfer/pull", post(pull::manual))
}

async fn identity(State(app): State<App>) -> Result<Json<Value>> {
    Ok(Json(json!({"source_id":app.transfer.local()?.id})))
}

async fn settings(State(app): State<App>) -> Result<Json<Value>> {
    spawn_blocking(move || {
        let root = &app.transfer.local()?.root;
        let mut config = storage::read_json(&root.join("settings.json"))?;
        let last = root.join("last-run.json");
        config["last_run"] = if last.exists() {
            storage::read_json(&last)?
        } else {
            Value::Null
        };
        Ok(Json(config))
    })
    .await?
}

async fn save_settings(State(app): State<App>, Input(value): Input<Value>) -> Result<Json<Value>> {
    let plan = Plan::parse(value)?;
    let sender = app.transfer.plan.clone();
    write(app, move |local| {
        storage::write_json(
            &local.root.join("settings.json"),
            &json!({"source_id":local.id, "plan":plan}),
        )?;
        sender.send_replace(Arc::new(plan));
        Ok(Json(json!({"saved":true})))
    })
    .await
}

async fn serve(path: PathBuf, headers: HeaderMap, download: bool) -> Result<Response> {
    let mut request = Request::new(Body::empty());
    *request.headers_mut() = headers;
    let mut response = ServeFile::new(path)
        .try_call(request)
        .await
        .map_err(Error::internal)?
        .into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/octet-stream"),
    );
    headers.insert(
        header::CONTENT_ENCODING,
        HeaderValue::from_static("identity"),
    );
    if download {
        headers.insert(
            header::CONTENT_DISPOSITION,
            HeaderValue::from_static("attachment; filename=\"data.axile\""),
        );
    }
    Ok(response)
}

async fn prepare_download(
    State(app): State<App>,
    Input(value): Input<Value>,
) -> Result<Json<Value>> {
    let plan = Plan::parse(value)?.range();
    write(app, move |local| {
        let report = local.export(&plan, "")?;
        let batch = report["manifest"]["batch"].as_str().unwrap();
        let size = local
            .package(batch)?
            .metadata()
            .map_err(Error::internal)?
            .len();
        Ok(Json(json!({"batch":batch,"size":size})))
    })
    .await
}

async fn download(
    State(app): State<App>,
    Path(batch): Path<String>,
    headers: HeaderMap,
) -> Result<Response> {
    let path = app.transfer.local()?.package(&batch)?;
    serve(path, headers, true).await
}

async fn cancel(State(app): State<App>, Path(batch): Path<String>) -> Result<Json<Value>> {
    write(app, move |local| {
        local.package(&batch)?;
        local
            .run("cancel_package", json!({"batch":batch}))
            .map(Json)
    })
    .await
}

async fn export(
    State(app): State<App>,
    q: Params,
    headers: HeaderMap,
    Input(value): Input<Value>,
) -> Result<Response> {
    let plan = Plan::parse(value)?.range();
    let requester = q.get("requester").unwrap_or_default().to_owned();
    let owner = app.clone();
    let path = write(app, move |local| {
        let result = local.export(&plan, &requester);
        if !requester.is_empty() {
            owner.transfer.cleanup.notify_one();
        }
        let package =
            result.map_err(|_| Error::new(409, "无法导出，请检查时间范围与数据库版本"))?;
        Ok(PathBuf::from(package["package"].as_str().unwrap()))
    })
    .await?;
    serve(path, headers, true).await
}

async fn import(State(app): State<App>, mut form: Multipart) -> Result<Json<Value>> {
    let mut file = form
        .next_field()
        .await
        .map_err(|e| Error::invalid(e.to_string()))?
        .filter(|f| f.name() == Some("file") && f.file_name().is_some())
        .ok_or_else(|| Error::invalid("缺少数据包"))?;
    let lock = app.transfer.lock.clone().lock_owned().await;
    let dir = tempfile::Builder::new()
        .prefix("upload-")
        .tempdir_in(&app.transfer.local()?.root)
        .map_err(Error::internal)?;
    let mut data = tokio::fs::File::create(dir.path().join("data.axile"))
        .await
        .map_err(Error::internal)?;
    let mut size = 0;
    while let Some(chunk) = app
        .stop
        .run_until_cancelled(file.chunk())
        .await
        .ok_or_else(|| Error::new(503, "服务正在关闭"))?
        .map_err(|e| Error::new(e.status().as_u16(), e.to_string()))?
    {
        size += chunk.len() as u64;
        if size > storage::MAX_BYTES {
            return Err(Error::new(413, "数据包过大，请缩短范围"));
        }
        data.write_all(&chunk).await.map_err(Error::internal)?;
    }
    data.flush().await.map_err(Error::internal)?;
    drop(data);
    app.jobs
        .in_flight
        .clone()
        .spawn(async move {
            let _lock = lock;
            install_package(app, dir).await
        })
        .await?
        .map(Json)
        .map_err(|_| {
            Error::new(
                409,
                "接收失败：请检查数据包完整性、版本和本机是否为空或属于同一来源；请暂停本机调度",
            )
        })
}

async fn install_package(app: App, dir: tempfile::TempDir) -> Result<Value> {
    let maintenance = app.replay.maintenance().await?;
    let owner = app.clone();
    let report = spawn_blocking(move || {
        let _maintenance = maintenance;
        owner.transfer.local()?.run(
            "import_package",
            json!({"package":dir.path().join("data.axile")}),
        )
    })
    .await??;
    register_code(
        &app,
        report["source_id"].as_str().unwrap(),
        report["algorithm_directories"].clone(),
    )
    .await?;
    Ok(report["receipt"].clone())
}

async fn register_code(app: &App, source: &str, roots: Value) -> Result<()> {
    if roots.as_array().is_some_and(|dirs| !dirs.is_empty()) {
        let source_root = app.transfer.local()?.root.join("algorithms").join(source);
        super::init::register_algorithms(app, source_root, roots).await?;
    }
    Ok(())
}

async fn acknowledge(State(app): State<App>, Input(body): Input<Value>) -> Result<Json<Value>> {
    let plan = Plan::parse(body["plan"].clone())?.range();
    let owner = app.clone();
    write(app, move |local| {
        let result = local.run(
            "acknowledge",
            json!({"receipt":body["receipt"], "plan":plan}),
        );
        // 写入清理标记后，释放 outbox 前仍可能出错。
        owner.transfer.cleanup.notify_one();
        result
            .map(Json)
            .map_err(|_| Error::new(409, "接收确认无效或清理未完成"))
    })
    .await
}

async fn prepare_move(
    State(app): State<App>,
    q: Params,
    Input(body): Input<Value>,
) -> Result<Response> {
    let plan = Plan::parse(body)?.range();
    let requester = q.get("requester").unwrap_or_default().to_owned();
    write(app, move |local| {
        let report = local
            .run(
                "prepare_direct",
                json!({"plan":plan,"requester":requester,"algorithm_directories":local.algorithms}),
            )
            .map_err(|_| Error::new(409, "无法创建在线迁移清单"))?;
        Ok(super::raw_json(serde_json::to_vec(&report)?))
    })
    .await
}

async fn recording(
    State(app): State<App>,
    Path((batch, name)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<Response> {
    let report = app
        .operation(
            storage::run,
            json!({"action":"direct_file","batch":batch,"name":name,"algorithm_directories":app.config["algorithm_directories"]}),
        )
        .await
        .map_err(|_| Error::new(404, "迁移文件不可用"))?;
    serve(
        PathBuf::from(report["path"].as_str().unwrap()),
        headers,
        false,
    )
    .await
}

pub(super) async fn start(app: &App) -> Result<JoinHandle<()>> {
    let database = app.database()?;
    let algorithms = app.config["algorithm_directories"].clone();
    let (local, plan) = spawn_blocking(move || Local::open(database, algorithms)).await??;
    app.transfer
        .local
        .set(local)
        .map_err(|_| Error::internal("传送服务重复启动"))?;
    app.transfer.plan.send_replace(Arc::new(plan));
    let app = app.clone();
    Ok(tokio::spawn(async move {
        tokio::join!(pull::scheduled(&app), cleanup(&app));
        drop(app.transfer.lock.lock().await);
    }))
}

async fn pending(app: &App) -> Result<Vec<String>> {
    let outbox = app.transfer.local()?.root.join("outbox");
    spawn_blocking(move || {
        let mut batches = Vec::new();
        if outbox.exists() {
            for entry in std::fs::read_dir(outbox).map_err(Error::internal)? {
                let entry = entry.map_err(Error::internal)?;
                if entry.path().join("cleanup-pending.json").is_file() {
                    batches.push(entry.file_name().to_string_lossy().into_owned());
                }
            }
            batches.sort();
        }
        Ok(batches)
    })
    .await?
}

async fn cleanup(app: &App) {
    loop {
        let batches = pending(app).await;
        if matches!(&batches, Ok(list) if list.is_empty()) {
            tokio::select! {
                _ = app.stop.cancelled() => return,
                _ = app.transfer.cleanup.notified() => continue,
            }
        }
        tokio::select! {
            _ = app.stop.cancelled() => return,
            _ = tokio::time::sleep(Duration::from_secs(60)) => {}
        }
        for batch in batches.unwrap_or_default() {
            if app.stop.is_cancelled() || !pull::quiet(app).await {
                break;
            }
            let result = write(app.clone(), move |local| {
                local.run("cleanup_acknowledged", json!({"batch":batch}))
            })
            .await;
            if result.is_err() {
                // @trace 数据传送清理未完成
                trace!();
            }
        }
    }
}
