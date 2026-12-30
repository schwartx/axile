//! 只读快照、按执行提取的 Trace 与证据归档共享预算，响应持有临时文件直至下载结束。
mod archive;
mod bindings;
mod privacy;
mod snapshot;

pub(crate) use bindings::register;
use std::collections::{HashMap, HashSet};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::{Duration, Instant};

use axum::{
    body::Body,
    extract::{Path, State},
    http::{header, HeaderMap, HeaderValue, Request},
    response::{IntoResponse, Response},
    routing::get,
    Router,
};
use futures_util::StreamExt;
use serde_json::{json, Value};
use tower_http::services::ServeFile;

use super::{params::Input, App, Error, Params, Result};

const MAX_EXECUTIONS: usize = 100;
const MAX_ROWS: u64 = 100_000;
const MAX_BYTES: u64 = 64 * 1024 * 1024;
const TIMEOUT: Duration = Duration::from_secs(60);

fn failure(code: &str, message: &str) -> Error {
    let status = match code {
        "EVIDENCE_NOT_FOUND" | "EVIDENCE_ACCOUNT_NOT_FOUND" => 404,
        "EVIDENCE_OWNER_CONFLICT" | "EVIDENCE_IDENTIFIER_CONFLICT" | "EVIDENCE_INVALID_DATA" => 409,
        "EVIDENCE_TOO_LARGE" | "EVIDENCE_TOO_MANY_EXECUTIONS" => 413,
        "EVIDENCE_TIMEOUT" | "EVIDENCE_CANCELLED" => 408,
        "EVIDENCE_READ" => return Error::internal(message),
        _ if code.starts_with("EVIDENCE_") => 422,
        _ => return Error::internal(message),
    };
    Error::new(status, json!({"code":code,"message":message}))
}

fn invalid(message: &str) -> Error {
    failure("EVIDENCE_INVALID_DATA", message)
}

fn timeout() -> Error {
    failure("EVIDENCE_TIMEOUT", "证据导出超时，请缩小范围")
}

struct Budget {
    started: Instant,
    cancelled: Arc<AtomicBool>,
    rows: u64,
    bytes: u64,
}

impl Budget {
    fn new() -> Self {
        Self {
            started: Instant::now(),
            cancelled: Arc::default(),
            rows: 0,
            bytes: 0,
        }
    }

    fn remaining(&self) -> u64 {
        MAX_BYTES - self.bytes
    }

    fn check(&mut self, rows: u64, size: u64) -> Result<()> {
        if self.cancelled.load(Ordering::Relaxed) {
            return Err(failure("EVIDENCE_CANCELLED", "证据导出已取消"));
        }
        if self.started.elapsed() > TIMEOUT {
            return Err(timeout());
        }
        if rows > MAX_ROWS - self.rows || size > self.remaining() {
            return Err(failure(
                "EVIDENCE_TOO_LARGE",
                "证据量超过导出上限，请缩小范围",
            ));
        }
        self.rows += rows;
        self.bytes += size;
        Ok(())
    }
}

// 请求超时或客户端中断时通知 SQLite 的 progress handler 及后续打包循环。
struct CancelOnDrop(Arc<AtomicBool>);
impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

pub(super) fn routes() -> Router<App> {
    Router::new()
        .route(
            "/account/executions/{execution_id}/evidence",
            get(execution),
        )
        .route("/account/{account_id}/evidence", get(window).post(selected))
}

async fn execution(
    State(app): State<App>,
    Path(id): Path<String>,
    query: Params,
    headers: HeaderMap,
) -> Result<Response> {
    download(app, query, headers, json!({"execution_id": id})).await
}

async fn window(
    State(app): State<App>,
    Path(id): Path<i64>,
    query: Params,
    headers: HeaderMap,
) -> Result<Response> {
    let dates = json!({
        "start_date": query.required("start_date")?,
        "end_date": query.required("end_date")?,
        "timezone": query.get("timezone").unwrap_or("Asia/Shanghai"),
        "legacy_timezone": query.get("legacy_timezone"),
    });
    download(
        app,
        query,
        headers,
        json!({"account_id": id, "window": dates}),
    )
    .await
}

async fn selected(
    State(app): State<App>,
    Path(id): Path<i64>,
    query: Params,
    headers: HeaderMap,
    Input(mut selection): Input<HashMap<String, Vec<String>>>,
) -> Result<Response> {
    let ids = selection
        .remove("execution_ids")
        .filter(|_| selection.is_empty())
        .ok_or_else(|| Error::invalid("请求只能包含 execution_ids"))?;
    if !(1..=MAX_EXECUTIONS).contains(&ids.len()) {
        return Err(Error::invalid("须选择 1～100 个执行"));
    }
    let mut seen = HashSet::new();
    if ids
        .iter()
        .any(|id| id.trim().is_empty() || id.chars().count() > 256 || !seen.insert(id))
    {
        return Err(Error::invalid(
            "execution_ids 须为不重复的非空标识，每项最多 256 字符",
        ));
    }
    download(
        app,
        query,
        headers,
        json!({"account_id": id, "execution_ids": ids}),
    )
    .await
}

async fn download(
    app: App,
    query: Params,
    headers: HeaderMap,
    selection: Value,
) -> Result<Response> {
    let database = app.database()?;
    let profile = query.get("profile").unwrap_or("shareable");
    if !matches!(profile, "shareable" | "internal") {
        return Err(Error::invalid("无效的证据导出范围"));
    }
    let single = selection.get("execution_id").is_some();
    let python = query.boolean("include_python_exception", false)?;
    if python {
        super::trace::origin(&headers)?;
        if profile != "internal" || !single {
            return Err(Error::invalid("Python 异常原文仅可随单次内部诊断导出"));
        }
    }
    let disposition = if single {
        "attachment; filename=\"axile-execution-evidence.zip\""
    } else {
        "attachment; filename=\"axile-account-evidence.zip\""
    };
    let internal = profile == "internal";
    serve(app, headers, disposition, move |app, file, budget| {
        let snapshot = snapshot::collect(&database, selection, budget)?;
        archive::business(app, file, snapshot, internal, python, budget)
    })
    .await
}

pub(super) async fn operation(
    app: App,
    headers: HeaderMap,
    account: i64,
    run: String,
    python: bool,
) -> Result<Response> {
    serve(
        app,
        headers,
        "attachment; filename=\"axile-operation-evidence.zip\"",
        move |app, file, budget| archive::operation(app, file, account, &run, python, budget),
    )
    .await
}

async fn serve(
    app: App,
    headers: HeaderMap,
    disposition: &'static str,
    build: impl FnOnce(&App, std::fs::File, &mut Budget) -> Result<()> + Send + 'static,
) -> Result<Response> {
    let mut budget = Budget::new();
    let cancel = CancelOnDrop(budget.cancelled.clone());
    let worker = app.jobs.in_flight.clone().spawn_blocking(move || {
        let (file, path) = tempfile::Builder::new()
            .prefix("axile-evidence-")
            .suffix(".zip")
            .tempfile()
            .map_err(Error::internal)?
            .into_parts();
        build(&app, file, &mut budget)?;
        Ok::<_, Error>(path)
    });
    let path = match tokio::time::timeout(TIMEOUT, worker).await {
        Ok(result) => result??,
        Err(_) => return Err(timeout()),
    };
    drop(cancel);

    let mut read = Request::new(Body::empty());
    *read.headers_mut() = headers;
    let response = ServeFile::new(&path)
        .try_call(read)
        .await
        .map_err(Error::internal)?;
    let (mut parts, body) = response.into_response().into_parts();
    for (key, value) in [
        (header::CACHE_CONTROL, "no-store"),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (header::CONTENT_DISPOSITION, disposition),
        (header::CONTENT_ENCODING, "identity"),
    ] {
        parts.headers.insert(key, HeaderValue::from_static(value));
    }
    let stream = async_stream::stream! {
        let _path = path;
        let mut chunks = body.into_data_stream();
        while let Some(chunk) = chunks.next().await {
            yield chunk;
        }
    };
    Ok(Response::from_parts(parts, Body::from_stream(stream)))
}
