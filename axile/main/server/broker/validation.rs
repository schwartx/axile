//! 凭据只用于一次验证。结果按版本长轮询，完整表格单独保存，取消后等 SDK 进程回收。
use std::{
    collections::HashMap,
    io,
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    body::to_bytes,
    extract::{Path, Request, State},
    http::{header, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use serde_json::{json, Value};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, Command},
    sync::{oneshot, watch},
    time::{timeout, Instant},
};
use tokio_util::sync::CancellationToken;

use super::super::{now, App, Error, Params, Result};

pub(super) fn routes() -> Router<App> {
    Router::new()
        .route("/broker-validations", post(create))
        .route(
            "/account/{account_id}/connection-validation",
            post(create_for_account),
        )
        .route(
            "/broker-validations/{validation_id}",
            get(read).delete(cancel),
        )
        .route(
            "/broker-validations/{validation_id}/steps/{step_id}/table",
            get(table),
        )
}

#[derive(Default)]
pub(in crate::supervisor::server) struct Validations(Mutex<HashMap<String, Arc<Job>>>);

struct Job {
    progress: watch::Sender<Snapshot>,
    stop: CancellationToken,
}

struct Snapshot {
    run: Value,
    tables: HashMap<String, Value>,
    expires: Option<Instant>,
}

impl Validations {
    fn get(&self, id: &str) -> Result<Arc<Job>> {
        let mut jobs = self.0.lock().unwrap();
        jobs.retain(|_, job| !job.expired());
        jobs.get(id)
            .cloned()
            .ok_or_else(|| rejection(404, "验证任务不存在或已过期，请重新验证"))
    }

    fn create(
        &self,
        app: &App,
        command: Command,
        mut run: Value,
        config: Value,
    ) -> Result<(Value, oneshot::Receiver<Result<()>>)> {
        let mut jobs = self.0.lock().unwrap();
        jobs.retain(|_, job| !job.expired());
        if jobs
            .values()
            .any(|job| job.progress.borrow().expires.is_none())
        {
            return Err(rejection(
                409,
                "已有连接验证正在运行，请等待完成或取消后重试",
            ));
        }
        if jobs.len() >= 128 {
            return Err(rejection(429, "验证任务过多，请稍后重试"));
        }
        let request = json!({"broker_type":run["broker_type"],"account_config":config});
        let id = run["run_id"].as_str().unwrap().to_owned();
        run["validation_id"] = json!(id);
        run["revision"] = json!(0);
        let job = Arc::new(Job {
            progress: watch::Sender::new(Snapshot {
                run: run.clone(),
                tables: HashMap::new(),
                expires: None,
            }),
            stop: app.stop.child_token(),
        });
        jobs.insert(id, job.clone());
        let (ready, accepted) = oneshot::channel();
        tokio::spawn(job.start(command, request, ready));
        Ok((run, accepted))
    }

    pub(in crate::supervisor::server) async fn close(&self) {
        let jobs = std::mem::take(&mut *self.0.lock().unwrap());
        for job in jobs.into_values() {
            if job.progress.borrow().expires.is_none() {
                job.cancel().await;
            }
        }
    }
}

impl Job {
    fn expired(&self) -> bool {
        self.progress
            .borrow()
            .expires
            .is_some_and(|t| Instant::now() >= t)
    }

    async fn cancel(&self) -> Value {
        self.stop.cancel();
        let mut reader = self.progress.subscribe();
        let result = reader
            .wait_for(|state| state.expires.is_some())
            .await
            .unwrap();
        result.run.clone()
    }

    fn publish_final(&self, mut run: Value) {
        self.progress.send_modify(|state| {
            run["revision"] = json!(state.run["revision"].as_u64().unwrap() + 1);
            state.run = run;
            state.expires = Some(Instant::now() + Duration::from_secs(600));
        });
    }

    async fn start(
        self: Arc<Self>,
        command: Command,
        request: Value,
        ready: oneshot::Sender<Result<()>>,
    ) {
        let mut ready = Some(ready);
        let result = self.spawn(command, request, &mut ready).await;
        let run = match result {
            Ok(run) => run,
            Err(error) => {
                let message = if error.kind() == io::ErrorKind::UnexpectedEof {
                    "验证进程异常退出，请检查 SDK 和运行环境"
                } else {
                    "验证进程初始化失败"
                };
                self.failed("CONNECTION.WORKER_FAILED", message, error.to_string())
            }
        };
        if let Some(tx) = ready {
            let error = match run.get("invalid") {
                Some(detail) => Error::invalid(detail.clone()),
                None => Error::new(503, "验证进程初始化失败"),
            };
            self.publish_final(self.finish("cancelled", Value::Null));
            let _ = tx.send(Err(error));
        } else {
            self.publish_final(run);
        }
    }

    fn step(&self, mut update: Value) {
        let Some(id) = update["id"].as_str().map(str::to_owned) else {
            return;
        };
        if !matches!(update["status"].as_str(), Some("running" | "passed")) {
            return;
        }
        self.progress.send_if_modified(|state| {
            let run = &mut state.run;
            let Some(step) = run["steps"]
                .as_array_mut()
                .unwrap()
                .iter_mut()
                .find(|s| s["id"] == id)
            else {
                return false;
            };
            if step["status"] == "passed" {
                return false;
            }
            let time = json!(now());
            if step["started_at"].is_null() {
                step["started_at"] = time.clone();
            }
            step["status"] = update["status"].take();
            if step["status"] == "passed" {
                step["finished_at"] = time;
            }
            let mut detail = update["details"].take();
            if detail["kind"] == "table" {
                detail["row_count"] = json!(detail["rows"].as_array().map_or(0, Vec::len));
                let rows = detail.as_object_mut().unwrap().remove("rows");
                let mut full = detail.clone();
                full["rows"] = rows.unwrap_or_else(|| json!([]));
                state.tables.insert(id, full);
            }
            if detail.is_object() {
                step["details"] = detail;
            }
            run["status"] = json!("running");
            run["revision"] = json!(run["revision"].as_u64().unwrap() + 1);
            true
        });
    }

    fn complete(&self, error: &Value) -> Value {
        let run = self.progress.borrow();
        let steps = run.run["steps"].as_array().unwrap();
        if error.is_null() {
            if steps.iter().all(|s| s["status"] == "passed") {
                return self.finish("succeeded", Value::Null);
            }
            return self.failed("CONNECTION.INCOMPLETE", "连接未完成全部检查", String::new());
        }
        let reason = if error["timed_out"] == true {
            "CONNECTION.STAGE_TIMEOUT"
        } else if error["error_id"].is_number() {
            "CONNECTION.BROKER_REJECTED"
        } else {
            error["code"].as_str().unwrap_or("CONNECTION.FAILED")
        };
        let message = if steps.iter().all(|s| s["status"] == "pending") {
            "连接验证初始化失败"
        } else {
            error["execution_error"]
                .as_str()
                .or(error["message"].as_str())
                .unwrap_or("连接验证失败")
        };
        self.finish("failed",json!({"reason_code":reason,"message":message,"error_id":error["error_id"],
            "traceback":error["traceback"],"details":error["broker_message"].as_str().or(error["technical_detail"].as_str()).or(error["message"].as_str())}))
    }

    fn failed(&self, reason: &str, message: &str, details: String) -> Value {
        self.finish("failed",json!({"reason_code":reason,"message":message,"details":details,"traceback":null,"error_id":null}))
    }

    fn finish(&self, status: &str, error: Value) -> Value {
        let mut run = self.progress.borrow().run.clone();
        let finished = now();
        let failed = status == "failed";
        for step in run["steps"].as_array_mut().unwrap() {
            match step["status"].as_str() {
                Some("pending") => step["status"] = json!("skipped"),
                Some("running") => {
                    step["status"] = if failed {
                        json!("failed")
                    } else {
                        json!("skipped")
                    };
                    step["error"] = error.clone();
                    step["finished_at"] = json!(finished);
                }
                _ => {}
            }
        }
        run["status"] = json!(status);
        run["finished_at"] = json!(finished);
        run["error"] = error;
        run
    }

    async fn spawn(
        &self,
        mut command: Command,
        request: Value,
        ready: &mut Option<oneshot::Sender<Result<()>>>,
    ) -> io::Result<Value> {
        if self.stop.is_cancelled() {
            return Ok(self.finish("cancelled", Value::Null));
        }
        let temporary = tempfile::Builder::new()
            .prefix("axile-validation-")
            .tempdir()?;
        let mut child = command
            .env("TMPDIR", temporary.path())
            .env("TEMP", temporary.path())
            .env("TMP", temporary.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        let result = tokio::select! {
            biased;
            _ = self.stop.cancelled() => Ok(self.finish("cancelled",Value::Null)),
            result = timeout(Duration::from_secs(180), self.monitor(&mut child, request, ready)) => match result {
                Ok(run) => run,
                Err(_) => Ok(self.failed("CONNECTION.TIMEOUT", "连接验证超时，请检查网络和测试柜台状态",String::new())),
            }
        };
        release(&mut child).await;
        result
    }

    async fn monitor(
        &self,
        child: &mut Child,
        request: Value,
        ready: &mut Option<oneshot::Sender<Result<()>>>,
    ) -> io::Result<Value> {
        {
            let mut input = child.stdin.take().unwrap();
            let bytes = serde_json::to_vec(&request)?;
            drop(request);
            input.write_all(&bytes).await?;
        }
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let first = lines
            .next_line()
            .await?
            .ok_or(io::ErrorKind::UnexpectedEof)?;
        let check: Value = serde_json::from_str(&first)?;
        if check["accepted"] != true {
            return Ok(check);
        }
        let _ = ready.take().unwrap().send(Ok(()));
        while let Some(line) = lines.next_line().await? {
            let update: Value = serde_json::from_str(&line)?;
            if update["done"] == true {
                return Ok(self.complete(&update["error"]));
            }
            self.step(update);
        }
        Err(io::ErrorKind::UnexpectedEof.into())
    }
}

async fn release(child: &mut Child) {
    if matches!(
        timeout(Duration::from_millis(500), child.wait()).await,
        Ok(Ok(_))
    ) {
        return;
    }
    #[cfg(unix)]
    if let Some(pid) = child.id() {
        // SAFETY: 当前对象独占该子进程，wait 尚未回收 PID。请求结束验证，随后等待进程回收。
        unsafe {
            libc::kill(pid as libc::pid_t, libc::SIGTERM);
        }
        if matches!(
            timeout(Duration::from_secs(3), child.wait()).await,
            Ok(Ok(_))
        ) {
            return;
        }
    }
    let _ = child.kill().await;
}

fn rejection(status: u16, message: &str) -> Error {
    Error::new(
        status,
        json!({"message":message,"technical_detail":message,"exception_type":"ValidationRejected"}),
    )
}

fn reply(status: StatusCode, data: Value) -> Response {
    (status, [(header::CACHE_CONTROL, "no-store")], Json(data)).into_response()
}

async fn create(State(app): State<App>, request: Request) -> Result<Response> {
    validate(app, None, request).await
}

async fn create_for_account(
    State(app): State<App>,
    Path(account_id): Path<i64>,
    request: Request,
) -> Result<Response> {
    validate(app, Some(account_id), request).await
}

async fn validate(app: App, account_id: Option<i64>, request: Request) -> Result<Response> {
    let data = to_bytes(request.into_body(), 64 * 1024)
        .await
        .map_err(|_| Error::new(413, "连接配置过大"))?;
    let payload: Value = serde_json::from_slice(&data)
        .map_err(|e| Error::invalid(format!("连接配置格式不正确：{e}")))?;
    let draft = payload["account_config"]
        .as_object()
        .ok_or_else(|| Error::invalid("请填写连接配置"))?;
    let (broker, config) = if let Some(id) = account_id {
        let mut account = app.account(id).await?;
        let mut config = account["account_config"].take();
        config
            .as_object_mut()
            .ok_or_else(|| Error::new(500, "账户配置无效"))?
            .extend(draft.clone());
        (account["broker_type"].take(), config)
    } else {
        if !payload["broker_type"].is_string() {
            return Err(Error::invalid("请指定交易接口"));
        }
        (
            payload["broker_type"].clone(),
            payload["account_config"].clone(),
        )
    };
    let broker = broker.as_str().unwrap().to_owned();
    let plugin = tokio::task::spawn_blocking({
        let broker = broker.clone();
        move || crate::broker_registry::find(&broker)
    })
    .await?
    .map_err(|e| Error::invalid(*e.details))?
    .ok_or_else(|| Error::invalid("交易接口不支持连接验证"))?;
    let mut steps = plugin.descriptor()["connection_validation"]["steps"]
        .as_array()
        .cloned()
        .ok_or_else(|| Error::invalid("交易接口不支持连接验证"))?;
    for (id, label) in
        crate::runtime::connection_checks(plugin.manifest["settlement_queries"] == true)
    {
        steps.push(json!({"id":id,"label":label}));
    }
    let mut command = if plugin.adapter() == Some("python") {
        let mut cmd = Command::new(app.config["executable"].as_str().unwrap());
        cmd.args([
            "-c",
            "from axile.shared._native import _core; _core.run_validation_worker()",
        ]);
        cmd
    } else {
        let bin = std::path::Path::new(app.config["package_root"].as_str().unwrap())
            .join("axile/shared/_native")
            .join(format!("axile-validate{}", std::env::consts::EXE_SUFFIX));
        Command::new(bin)
    };
    if std::env::var_os("VIRTUAL_ENV").is_none() {
        command.env("VIRTUAL_ENV", app.config["prefix"].as_str().unwrap());
    }
    let steps: Vec<_> = steps
        .iter()
        .map(|step| {
            json!({
                "id":step["id"], "label":step["label"], "status":"pending",
                "started_at":null, "finished_at":null, "error":null, "details":null
            })
        })
        .collect();
    let progress = json!({
        "run_id":crate::runtime::id(), "broker_type":broker, "purpose":"validation",
        "status":"queued", "steps":steps, "created_at":now(), "finished_at":null, "error":null
    });
    let (run, accepted) = app.validations.create(&app, command, progress, config)?;
    if let Err(error) = accepted.await.map_err(Error::internal)? {
        app.validations
            .0
            .lock()
            .unwrap()
            .remove(run["run_id"].as_str().unwrap());
        return Err(error);
    }
    Ok(reply(StatusCode::ACCEPTED, run))
}

async fn read(State(app): State<App>, Path(id): Path<String>, params: Params) -> Result<Response> {
    let after = params.optional_int("after", i64::MIN, i64::MAX)?;
    let job = app.validations.get(&id)?;
    let mut reader = job.progress.subscribe();
    let state = reader
        .wait_for(|state| state.expires.is_some() || state.run["revision"].as_i64() != after)
        .await
        .unwrap();
    Ok(reply(StatusCode::OK, state.run.clone()))
}

async fn cancel(State(app): State<App>, Path(id): Path<String>) -> Result<Response> {
    let job = app.validations.get(&id)?;
    Ok(reply(StatusCode::OK, job.cancel().await))
}

async fn table(
    State(app): State<App>,
    Path((id, step)): Path<(String, String)>,
) -> Result<Response> {
    let job = app.validations.get(&id)?;
    let table = job
        .progress
        .borrow()
        .tables
        .get(&step)
        .cloned()
        .ok_or_else(|| rejection(404, "该检查项尚无记录表格"))?;
    Ok(reply(StatusCode::OK, table))
}
