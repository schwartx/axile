//! The Python CLI owns process signals. Tokio owns the listener, connections and jobs.
mod analysis;
mod background;
mod broker;
mod catalog;
mod control;
mod editor;
mod error;
mod events;
pub(crate) mod evidence;
mod history;
mod init;
mod lifecycle;
mod notifications;
mod params;
mod plugin;
mod portfolio;
mod python;
mod replay;
mod settlement;
mod timecheck;
pub(super) mod trace;
mod transfer;
mod websocket;

pub(crate) use init::Settings;
use params::Params;

use std::net::{IpAddr, Ipv4Addr};
use std::path::PathBuf;
use std::sync::Arc;

use axile_storage::error::AnalysisError;
use axum::{
    extract::{Request, State},
    http::{header, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
    Json, Router,
};
use pyo3::prelude::*;
use pyo3_async_runtimes::tokio::future_into_py;
use serde_json::Value;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;
use tower_http::{
    compression::{
        predicate::{DefaultPredicate, SizeAbove},
        CompressionLayer,
    },
    services::ServeFile,
};

use super::{api::AccountSupervisor, Manager};
use error::{Error, Result};

pub(super) type App = Arc<Service>;

pub(super) struct Service {
    supervisor: Option<Arc<Manager>>,
    python: python::Callbacks,
    static_root: PathBuf,
    config: Value,
    requirements: notifications::Requirements,
    plugins: tokio::sync::OnceCell<Value>,
    stop: CancellationToken,
    events: events::Streams,
    jobs: background::Jobs,
    time: timecheck::TimeCheck,
    init: tokio::sync::RwLock<Value>,
    transfer: transfer::Transfer,
    replay: replay::Readers,
    refresh: lifecycle::RefreshLocks,
    repairs: analysis::Repairs,
    validations: broker::Validations,
}

impl Service {
    async fn plugins(&self) -> Result<&Value> {
        self.plugins.get_or_try_init(broker::capabilities).await
    }

    async fn account(&self, id: i64) -> Result<Value> {
        let value = self
            .operation(
                axile_storage::account::account_get,
                serde_json::json!({"account_id":id}),
            )
            .await?;
        if value.is_null() {
            return Err(Error::new(404, "账户不存在"));
        }
        Ok(value)
    }

    fn manager(&self) -> Result<&Arc<Manager>> {
        self.supervisor
            .as_ref()
            .ok_or_else(|| Error::new(503, "系统尚未完成初始化"))
    }

    fn database(&self) -> Result<String> {
        Ok(self.manager()?.options.database.clone())
    }

    async fn db<T: Send + 'static>(
        &self,
        operation: impl FnOnce(&str) -> std::result::Result<T, AnalysisError> + Send + 'static,
    ) -> Result<T> {
        let path = self.database()?;
        // HTTP 取消不会停止已交给 SQLite 的操作。关库前等实际执行线程完成。
        Ok(self
            .jobs
            .in_flight
            .spawn_blocking(move || operation(&path))
            .await??)
    }

    async fn operation<T: Send + 'static>(
        &self,
        f: fn(&str, &Value) -> std::result::Result<T, AnalysisError>,
        request: Value,
    ) -> Result<T> {
        self.db(move |path| f(path, &request)).await
    }
}

fn now() -> String {
    super::observation().1
}

fn raw_json(body: Vec<u8>) -> Response {
    ([(header::CONTENT_TYPE, "application/json")], body).into_response()
}

async fn index(State(app): State<App>, request: Request) -> Response {
    ServeFile::new(app.static_root.join("index.html"))
        .oneshot(request)
        .await
        .unwrap()
        .into_response()
}

async fn static_file(
    State(app): State<App>,
    axum::extract::Path(path): axum::extract::Path<String>,
    request: Request,
) -> Response {
    if path == "api/v1"
        || path.starts_with("api/v1/")
        || path.starts_with("ws/")
        || path.starts_with("redoc")
        || path.starts_with("openapi.json")
        || matches!(path.trim_end_matches('/'), "docs" | "docs/oauth2-redirect")
    {
        return Error::new(404, "Not Found").into_response();
    }
    if !std::path::Path::new(&path)
        .components()
        .all(|c| matches!(c, std::path::Component::Normal(_)))
    {
        return StatusCode::NOT_FOUND.into_response();
    }
    if let Ok(file) = tokio::fs::canonicalize(app.static_root.join(&path)).await {
        if file.starts_with(&app.static_root)
            && tokio::fs::metadata(&file).await.is_ok_and(|m| m.is_file())
        {
            return ServeFile::new(file)
                .oneshot(request)
                .await
                .unwrap()
                .into_response();
        }
    }
    if path.starts_with("assets/") {
        return StatusCode::NOT_FOUND.into_response();
    }
    index(State(app), request).await
}

fn begin_request(kind: &str) {
    // @trace $服务操作
    trace!(kind);
}

fn select_request(account: i64) {
    use crate::runtime::trace::Operation;
    if Operation::select(account) {
        if let Some(op) = Operation::current() {
            begin_request(op.kind());
        }
    }
}

async fn api_request(
    State(app): State<App>,
    request: Request,
    next: axum::middleware::Next,
) -> Response {
    let operation = trace::request_scope(&request);
    let call = finish_request(app, request, next);
    let Some(op) = operation else {
        return call.await;
    };
    let mut response = op
        .scope(async {
            if op.assigned() {
                begin_request(op.kind());
            }
            let response = call.await;
            // @trace $服务响应
            trace!(status = response.status());
            response
        })
        .await;
    if let Ok(id) = op.id().parse() {
        response.headers_mut().insert("x-axile-run", id);
        response
            .headers_mut()
            .insert("x-axile-account", op.account().into());
    }
    response
}

async fn finish_request(app: App, request: Request, next: axum::middleware::Next) -> Response {
    // 与原服务相同，关停后最多等待五秒钟读取未完整发送的请求。已提交的写入另行排空。
    let response = tokio::select! {
        response = next.run(request) => response,
        _ = async { app.stop.cancelled().await; tokio::time::sleep(std::time::Duration::from_secs(5)).await; } =>
            return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    // Axum extractors return text errors. Keep the validation envelope expected by the UI.
    if matches!(response.status().as_u16(), 400 | 415 | 422)
        && response
            .headers()
            .get(header::CONTENT_TYPE)
            .is_some_and(|h| h.as_bytes().starts_with(b"text/plain"))
    {
        let body = axum::body::to_bytes(response.into_body(), 65536)
            .await
            .unwrap_or_default();
        let message = String::from_utf8_lossy(&body);
        let source = if message.starts_with("Invalid URL") {
            "path"
        } else if message.contains("query") {
            "query"
        } else {
            "body"
        };
        return Error::invalid(
            serde_json::json!([{"loc":[source],"msg":message,"type":"value_error","input":null}]),
        )
        .into_response();
    }
    response
}

// 仅在未命中路由时切换尾斜杠。命中后返回 307，绝不在重定向前调用业务处理函数。
fn with_slash_redirects(api: Router) -> Router {
    let missing = || async { Error::new(404, "Not Found") };
    let redirects = api
        .clone()
        .route_layer(axum::middleware::from_fn(
            |request: Request, _: axum::middleware::Next| async move {
                (
                    StatusCode::TEMPORARY_REDIRECT,
                    [(header::LOCATION, format!("/api/v1{}", request.uri()))],
                )
            },
        ))
        .fallback(missing);
    api.fallback(move |mut request: Request| async move {
        let uri = request.uri();
        let path = uri.path();
        let alternative = if path.ends_with('/') {
            path.trim_end_matches('/').to_string()
        } else {
            format!("{path}/")
        };
        if alternative.is_empty() || request.headers().contains_key(header::UPGRADE) {
            return missing().await.into_response();
        }
        let query = uri.query().map(|q| format!("?{q}")).unwrap_or_default();
        let Ok(uri) = format!("{alternative}{query}").parse() else {
            return missing().await.into_response();
        };
        *request.uri_mut() = uri;
        redirects.oneshot(request).await.unwrap()
    })
}

fn router(app: App) -> Router {
    use tower_http::compression::predicate::Predicate;
    let api = Router::new()
        .route("/utils/health-check/", get(|| async { Json(true) }))
        .route("/runtime", get(websocket::runtime))
        .merge(events::routes())
        .merge(analysis::routes())
        .merge(broker::routes())
        .merge(catalog::routes())
        .merge(control::routes())
        .merge(editor::routes())
        .merge(evidence::routes())
        .merge(history::routes())
        .merge(init::routes())
        .merge(lifecycle::routes())
        .merge(notifications::routes())
        .merge(portfolio::routes())
        .merge(replay::routes())
        .merge(settlement::routes())
        .merge(timecheck::routes())
        .merge(trace::routes())
        .merge(transfer::routes())
        .layer(axum::middleware::from_fn_with_state(
            app.clone(),
            api_request,
        ));
    let diagnostic = app
        .supervisor
        .as_ref()
        .is_some_and(|manager| manager.options.diagnostic);
    let api = if diagnostic {
        api.layer(axum::middleware::from_fn(
            |req: Request, next: axum::middleware::Next| async move {
                if req.method() != http::Method::GET || req.headers().contains_key(header::UPGRADE)
                {
                    return StatusCode::METHOD_NOT_ALLOWED.into_response();
                }
                next.run(req).await
            },
        ))
    } else {
        api
    };
    Router::new()
        .nest_service("/api/v1", with_slash_redirects(api.with_state(app.clone())))
        .route("/", get(index))
        .route("/{*path}", get(static_file))
        .layer(
            CompressionLayer::new()
                .quality(tower_http::CompressionLevel::Fastest)
                .compress_when(DefaultPredicate::new().and(SizeAbove::new(4096))),
        )
        .with_state(app)
}

#[pyclass]
pub(super) struct Server {
    #[pyo3(get)]
    port: u16,
    stop: CancellationToken,
    running: Option<tokio::task::JoinHandle<PyResult<()>>>,
}

fn startup_error(error: Error) -> PyErr {
    pyo3::exceptions::PyRuntimeError::new_err(error.1.to_string())
}

#[pymethods]
impl Server {
    #[staticmethod]
    #[pyo3(signature=(address, static_root, settings, config, callbacks, supervisor=None))]
    fn start<'py>(
        py: Python<'py>,
        address: (&str, u16),
        static_root: PathBuf,
        settings: &Settings,
        config: &Bound<'_, pyo3::types::PyDict>,
        callbacks: std::collections::HashMap<String, Py<PyAny>>,
        supervisor: Option<&AccountSupervisor>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let (host, port) = address;
        let ip = match host {
            "localhost" => IpAddr::V4(Ipv4Addr::LOCALHOST),
            _ => host
                .parse()
                .map_err(|_| pyo3::exceptions::PyValueError::new_err("无效的监听地址"))?,
        };
        if !ip.is_loopback() {
            return Err(pyo3::exceptions::PyValueError::new_err("仅允许回环地址"));
        }
        let mut config = crate::bindings::codec::payload(config.as_any())?;
        let init = serde_json::to_value(settings)
            .map_err(|e| pyo3::exceptions::PyValueError::new_err(e.to_string()))?;
        config["time_check_first_run"] = init["time_check_first_run"].clone();
        let (jobs, receiver) = background::Jobs::new();
        let app = Arc::new(Service {
            supervisor: supervisor.map(|s| s.0.clone()),
            python: python::Callbacks::new(py, callbacks)?,
            static_root: static_root.canonicalize().unwrap_or(static_root),
            init: tokio::sync::RwLock::new(init),
            config,
            requirements: Default::default(),
            plugins: Default::default(),
            stop: CancellationToken::new(),
            events: Default::default(),
            jobs,
            time: Default::default(),
            validations: Default::default(),
            transfer: Default::default(),
            replay: Default::default(),
            refresh: Default::default(),
            repairs: Default::default(),
        });
        future_into_py(py, async move {
            let listener = if app.config["headless"] == true {
                None
            } else {
                Some(TcpListener::bind((ip, port)).await?)
            };
            let port = match &listener {
                Some(socket) => socket.local_addr()?.port(),
                None => 0,
            };
            // 两个不同端口不能同时恢复同一库的账户、额度与通知。
            let lease =
                if let Some(manager) = app.supervisor.as_ref().filter(|m| !m.options.diagnostic) {
                    let path = manager.options.database.clone();
                    Some(
                        tokio::task::spawn_blocking(move || {
                            axile_storage::server::lock_supervisor(std::path::Path::new(&path))
                        })
                        .await
                        .map_err(|error| {
                            pyo3::exceptions::PyRuntimeError::new_err(error.to_string())
                        })??,
                    )
                } else {
                    None
                };
            let jobs = background::start(&app, receiver)
                .await
                .map_err(startup_error)?;
            let stop = app.stop.clone();
            let running = tokio::spawn(async move {
                let _lease = lease;
                let result = match listener {
                    Some(socket) => {
                        axum::serve(socket, router(app.clone()))
                            .with_graceful_shutdown(app.stop.clone().cancelled_owned())
                            .await
                    }
                    None => {
                        app.stop.cancelled().await;
                        Ok(())
                    }
                };
                background::shutdown(&app, jobs)
                    .await
                    .map_err(startup_error)?;
                result?;
                Ok(())
            });
            Ok(Self {
                port,
                stop,
                running: Some(running),
            })
        })
    }

    fn stop(&self) {
        self.stop.cancel();
    }

    fn wait<'py>(&mut self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let running = self
            .running
            .take()
            .ok_or_else(|| pyo3::exceptions::PyRuntimeError::new_err("已经开始等待服务结束"))?;
        future_into_py(py, async move {
            running
                .await
                .map_err(|e| pyo3::exceptions::PyRuntimeError::new_err(e.to_string()))?
        })
    }
}
