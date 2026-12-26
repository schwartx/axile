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
use crate::runtime::trace::Operation;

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
    account_id: Option<i64>,
    progress: watch::Sender<Snapshot>,
    stop: CancellationToken,
}

struct Snapshot {
    run: Value,
    tables: HashMap<String, Value>,
    expires: Option<Instant>,
}

impl Validations {
    pub(in crate::supervisor::server) fn owns_pre_account(&self, run: &str) -> bool {
        self.get(run).is_ok_and(|job| job.account_id.is_none())
    }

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
        account_id: Option<i64>,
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
        // The owner comes from the validated route. A draft cannot supply it.
        let request = json!({
            "broker_type":run["broker_type"], "account_config":config,
            "run_id":run["run_id"], "account_id":account_id
        });
        let id = run["run_id"].as_str().unwrap().to_owned();
        run["validation_id"] = json!(id);
        run["revision"] = json!(0);
        let job = Arc::new(Job {
            account_id,
            progress: watch::Sender::new(Snapshot {
                run: run.clone(),
                tables: HashMap::new(),
                expires: None,
            }),
            stop: app.stop.child_token(),
        });
        let op = Operation::validation(account_id, id.clone());
        jobs.insert(id, job.clone());
        let (ready, accepted) = oneshot::channel();
        let app = app.clone();
        tokio::spawn(async move { op.scope(job.start(app, command, request, ready)).await });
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
        app: App,
        command: Command,
        request: Value,
        ready: oneshot::Sender<Result<()>>,
    ) {
        // @trace 开始验证账户连接
        trace!();
        let mut ready = Some(ready);
        let result = self.spawn(&app, command, request, &mut ready).await;
        let run = match result {
            Ok(run) => run,
            Err(error) => {
                crate::runtime::trace::lost();
                // @trace $验证进程
                trace!(eof = error.kind() == io::ErrorKind::UnexpectedEof);
                self.finish("failed")
            }
        };
        if let Some(tx) = ready {
            let error = match run.get("invalid") {
                Some(detail) => Error::invalid(detail.clone()),
                None => Error::new(503, "验证进程初始化失败"),
            };
            self.publish_final(self.finish("cancelled"));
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

    fn complete(&self, passed: bool) -> Value {
        if passed
            && self.progress.borrow().run["steps"]
                .as_array()
                .unwrap()
                .iter()
                .all(|s| s["status"] == "passed")
        {
            return self.finish("succeeded");
        }
        if passed {
            // @trace 验证未返回全部必需步骤
            trace!();
        }
        self.finish("failed")
    }

    fn finish(&self, status: &str) -> Value {
        // @trace $验证结果
        trace!(status);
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
                    step["finished_at"] = json!(finished);
                }
                _ => {}
            }
        }
        run["status"] = json!(status);
        run["finished_at"] = json!(finished);
        run
    }

    async fn spawn(
        &self,
        app: &App,
        mut command: Command,
        request: Value,
        ready: &mut Option<oneshot::Sender<Result<()>>>,
    ) -> io::Result<Value> {
        if self.stop.is_cancelled() {
            return Ok(self.finish("cancelled"));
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
        let pid = child.id();
        let limit = Duration::from_secs(180);
        let result = tokio::select! {
            biased;
            _ = self.stop.cancelled() => {
                crate::runtime::trace::lost();
                Ok(self.finish("cancelled"))
            },
            result = timeout(limit, self.monitor(&mut child, request, ready)) => match result {
                Ok(run) => run,
                Err(_) => {
                    crate::runtime::trace::lost();
                    // @summary 验证超过 {seconds} 秒，已停止，请检查网络和柜台状态
                    trace!(seconds = limit.as_secs());
                    Ok(self.finish("failed"))
                },
            }
        };
        release(&mut child).await;
        // Reaping does not wait for SQLite. An immediate read can report "not collected yet".
        if let Some(pid) = pid {
            let app = app.clone();
            tokio::spawn(async move {
                super::super::trace::collect(&app, Some(pid.into())).await;
            });
        }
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
            return Ok(Operation::receive_reply(check));
        }
        let _ = ready.take().unwrap().send(Ok(()));
        while let Some(line) = lines.next_line().await? {
            let update: Value = serde_json::from_str(&line)?;
            if update["done"] == true {
                let update = Operation::receive_reply(update);
                return Ok(self.complete(update["passed"] == true));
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
    Error::new(status, json!({"message":message}))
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
    let steps = super::validation_steps(&plugin.manifest)?;
    let command = app.broker_command(&plugin);
    let steps: Vec<_> = steps
        .iter()
        .map(|step| {
            json!({
                "id":step["id"], "label":step["label"], "status":"pending",
                "started_at":null, "finished_at":null, "details":null
            })
        })
        .collect();
    let progress = json!({
        "run_id":crate::runtime::id(), "broker_type":broker, "purpose":"validation",
        "status":"queued", "steps":steps, "created_at":now(), "finished_at":null
    });
    let (run, accepted) = app
        .validations
        .create(&app, command, account_id, progress, config)?;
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
