//! 主服务校验行情草稿，复用账户会话或启动只读查询进程。
mod templates;
mod validation;

use crate::supervisor::server::params::Input;
use axum::{
    extract::{Path, State},
    http::{header, HeaderMap},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{fs, io, path::PathBuf};

use super::{App, Error, Params, Result};
pub(super) use validation::Validations;

pub(super) fn routes() -> Router<App> {
    Router::new()
        .route("/utils/directories", get(directories))
        .route("/algorithms", get(algorithms))
        .route("/algorithms/discover", get(discover))
        .route("/algorithms/load", post(load))
        .route("/capabilities/brokers", get(brokers))
        .route(
            "/capabilities/brokers/{broker_type}/algorithm-scope",
            get(scope),
        )
        .route("/capabilities/futures-close-presets", get(presets))
        .route("/account/signal/quote-test", post(test_quotes))
        .merge(validation::routes())
}

fn directory(raw: &str) -> Result<PathBuf> {
    let path = std::path::Path::new(raw);
    let expanded = if let Ok(relative) = path.strip_prefix("~") {
        std::env::home_dir()
            .ok_or_else(|| Error::new(403, "无法访问该目录"))?
            .join(relative)
    } else if raw.is_empty() {
        PathBuf::from(".")
    } else {
        path.to_owned()
    };
    let path = fs::canonicalize(expanded).map_err(|error| match error.kind() {
        io::ErrorKind::NotFound => Error::new(404, "目录不存在"),
        _ => Error::new(403, "无法访问该目录"),
    })?;
    if !path.is_dir() {
        return Err(Error::new(400, "路径不是目录"));
    }
    Ok(path)
}

fn display(path: &std::path::Path) -> String {
    let text = path.to_string_lossy();
    #[cfg(windows)]
    {
        if let Some(share) = text.strip_prefix(r"\\?\UNC\") {
            return format!(r"\\{share}");
        }
        if let Some(drive) = text.strip_prefix(r"\\?\") {
            return drive.to_owned();
        }
    }
    text.into_owned()
}

async fn directories(q: Params) -> Result<Json<Value>> {
    tokio::task::spawn_blocking(move || {
        let path = directory(q.get("path").unwrap_or("."))?;
        let denied = |_| Error::new(403, "没有权限读取该目录");
        let mut entries = Vec::new();
        for entry in fs::read_dir(&path).map_err(denied)? {
            let child = entry.map_err(denied)?.path();
            if child.is_dir() {
                entries.push(json!({"name":child.file_name().unwrap().to_string_lossy(),"path":display(&child)}));
            }
        }
        entries.sort_by_cached_key(|entry| entry["name"].as_str().unwrap().to_lowercase());
        Ok(Json(json!({"path": display(&path), "parent":path.parent().map(display), "entries":entries})))
    }).await?
}

pub(super) fn scan(raw: &str) -> Result<Value> {
    let path = directory(raw)?;
    let preview = axile_storage::server::scan_algorithm_directory(&path)
        .map_err(|_| Error::new(403, "无法读取该目录"))?;
    let data = serde_json::to_value(preview).map_err(Error::internal)?;
    #[cfg(windows)]
    let data = {
        let mut data = data;
        data["path"] = json!(display(&path));
        data["parent"] = json!(path.parent().map(display));
        for entry in data["entries"].as_array_mut().unwrap() {
            entry["path"] = json!(display(&path.join(entry["name"].as_str().unwrap())));
        }
        data
    };
    Ok(data)
}

async fn discover(q: Params) -> Result<Json<Value>> {
    tokio::task::spawn_blocking(move || scan(q.get("path").unwrap_or(".")).map(Json)).await?
}

#[derive(Deserialize)]
struct AlgorithmFile {
    directory: String,
    file: String,
}

async fn load(State(app): State<App>, Input(request): Input<AlgorithmFile>) -> Result<Json<Value>> {
    let directory = request.directory;
    let mut preview = tokio::task::spawn_blocking(move || scan(&directory))
        .await?
        .map_err(|_| Error::new(400, "无法读取目录"))?;
    preview["entries"].take();
    app.python
        .call(
            "load_algorithm",
            json!({"preview":preview,"file":request.file}),
        )
        .await
        .map(Json)
}

async fn algorithms(State(app): State<App>) -> Result<Json<Value>> {
    app.python
        .call("list_algorithms", json!({}))
        .await
        .map(Json)
}

fn validation_steps(info: &Value) -> Result<Vec<Value>> {
    let mut steps = info["descriptor"]["connection_validation"]["steps"]
        .as_array()
        .cloned()
        .ok_or_else(|| Error::invalid("交易接口不支持连接验证"))?;
    for (id, label) in crate::runtime::connection_checks(info["settlement_queries"] == true) {
        steps.push(json!({"id":id,"label":label}));
    }
    Ok(steps)
}

pub(super) async fn capabilities() -> Result<Value> {
    let items = tokio::task::spawn_blocking(|| crate::broker_registry::manifests(true))
        .await?
        .map_err(|e| Error::invalid(*e.details))?;
    let schedules = templates::schedules();
    let mut result = json!({
        "brokers": {}, "broker_order": [], "futures": {}, "markets": {},
        "cash_flow_brokers": {},
    });
    for info in items {
        let descriptor = &info["descriptor"];
        let id = descriptor["broker_type"].as_str().unwrap();
        result["broker_order"]
            .as_array_mut()
            .unwrap()
            .push(json!(id));
        result["futures"][id] = json!(crate::instrument::is_domestic_future(
            info["instrument_kind"].as_str().unwrap()
        ));
        result["cash_flow_brokers"][id] = json!({
            "currency": descriptor["currency"], "sync_supported": descriptor["cash_flow_sync"],
        });
        if let Some(market) = descriptor["market"]["id"].as_str() {
            result["markets"][market] = descriptor["market"]["schedule"].clone();
        }
        result["brokers"][id] = public_descriptor(&info, &schedules)?;
    }
    Ok(result)
}

fn public_descriptor(info: &Value, schedules: &Value) -> Result<Value> {
    let descriptor = &info["descriptor"];
    let mut public = json!({});
    for key in [
        "equity_help",
        "futures_close",
        "algorithm_scope",
        "broker_type",
        "label",
        "description",
        "icon",
        "market",
        "currency",
        "units",
        "ui",
        "replay",
        "defaults",
        "leverage",
        "account_form",
        "portfolio",
        "simulation_account",
        "connection_steps",
        "connection_validation",
    ] {
        if let Some(value) = descriptor.get(key) {
            public[key] = value.clone();
        }
    }
    if let Some(schedule) = descriptor["market"]["schedule"].as_str() {
        public["market"]["schedule"] = schedules
            .get(schedule)
            .ok_or_else(|| Error::invalid(format!("未知市场时段 {schedule}")))?
            .clone();
    }
    if !descriptor["connection_validation"].is_null() {
        public["connection_validation"]["steps"] = Value::Array(validation_steps(info)?);
    }
    let missing = match info.get("missing_packages") {
        Some(packages) => packages.clone(),
        None if info["installed"] == false => json!([descriptor["broker_type"]]),
        None => json!([]),
    };
    let available = missing == json!([]);
    public["available"] = json!(available);
    public["missing_packages"] = missing;
    public["install_extra"] = info["install_extra"].clone();
    public["realtime_equity"] = json!(!descriptor["valuation"].is_null());
    public["supports_trading"] = json!(info["supports_trading"] != false);
    public["signal_quotes"] = json!(info["signal_quotes"] == true);
    public["independent_parameters"] = json!(info["independent_parameters"] == true);
    public["signal_parameters"] = json!(info["signal_parameters"] == true);
    public["independent_market_data"] = json!(available && !info["market_fields"].is_null());
    public["history_repair"] = [
        ("quotes", "history_prices"),
        ("trades", "history_trades"),
        ("income", "income_history"),
    ]
    .into_iter()
    .filter_map(|(kind, key)| (info[key] == true).then(|| json!(kind)))
    .collect();
    Ok(public)
}

async fn brokers(State(app): State<App>) -> Result<Response> {
    let plugins = app.plugins().await?;
    let brokers = &plugins["brokers"];
    let ordered: Vec<_> = plugins["broker_order"]
        .as_array()
        .unwrap()
        .iter()
        .map(|id| &brokers[id.as_str().unwrap()])
        .collect();
    Ok(Json(ordered).into_response())
}

async fn scope(
    State(app): State<App>,
    Path(broker_type): Path<String>,
    q: Params,
) -> Result<Response> {
    let code = q.required("code")?;
    if !(1..=80).contains(&code.chars().count()) {
        return Err(Error::invalid("品种代码长度须为 1 至 80 个字符"));
    }
    let broker = broker_type.trim().to_lowercase();
    if !crate::broker_registry::is_native(&broker).map_err(Error::internal)?
        && app.plugins().await?["brokers"].get(&broker).is_none()
    {
        return Err(Error::new(404, "交易接口不存在"));
    }
    let code = code.to_owned();
    let (_, normalized) = tokio::task::spawn_blocking(move || {
        crate::broker_registry::algorithm_context(&broker, "", vec![code])
    })
    .await?
    .map_err(|e| Error::invalid(*e.details))?;
    Ok(Json(json!({"code":normalized[0]})).into_response())
}

// 预压缩文件小于全局压缩阈值，单独协商。质量相同时沿用 Zstd 预设。
fn prefers_zstd(headers: &HeaderMap) -> bool {
    let (mut zstd, mut gzip, mut wildcard) = (None, None, 0.0);
    for header in headers.get_all(header::ACCEPT_ENCODING) {
        for entry in header.to_str().unwrap_or_default().split(',') {
            let mut parts = entry.split(';');
            let name = parts.next().unwrap().trim();
            let mut quality = 1.0;
            for (key, value) in parts.filter_map(|param| param.split_once('=')) {
                if key.trim().eq_ignore_ascii_case("q") {
                    quality = value
                        .trim()
                        .parse::<f32>()
                        .ok()
                        .filter(|q| (0.0..=1.0).contains(q))
                        .unwrap_or(0.0);
                }
            }
            if name.eq_ignore_ascii_case("zstd") {
                zstd = Some(quality);
            } else if name.eq_ignore_ascii_case("gzip") {
                gzip = Some(quality);
            } else if name == "*" {
                wildcard = quality;
            }
        }
    }
    let zstd = zstd.unwrap_or(wildcard);
    zstd > 0.0 && zstd >= gzip.unwrap_or(wildcard)
}

async fn presets(headers: HeaderMap) -> Response {
    let compressed = prefers_zstd(&headers);
    let mut response = (
        [
            (header::CONTENT_TYPE, "application/json"),
            (header::VARY, "Accept-Encoding"),
        ],
        crate::futures_close::futures_close_presets(compressed),
    )
        .into_response();
    if compressed {
        response
            .headers_mut()
            .insert(header::CONTENT_ENCODING, "zstd".parse().unwrap());
    }
    response
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct QuoteTest {
    quote_source: Value,
    follow_account_id: Option<i64>,
    symbols: Vec<String>,
}

async fn test_quotes(
    State(app): State<App>,
    Input(payload): Input<QuoteTest>,
) -> Result<Json<Value>> {
    if !(1..=10).contains(&payload.symbols.len())
        || payload
            .symbols
            .iter()
            .any(|symbol| !(1..=80).contains(&symbol.chars().count()))
    {
        return Err(Error::invalid(
            "每次测试 1 至 10 个标的，代码长度为 1 至 80 个字符",
        ));
    }
    let mut symbols = Vec::new();
    for symbol in payload.symbols {
        if !symbols.contains(&symbol) {
            symbols.push(symbol);
        }
    }
    let input = payload.quote_source;
    let follow = payload.follow_account_id;
    let path = app.database()?;
    let (source, market) = tokio::task::spawn_blocking(move || {
        let source = crate::broker_registry::quote_source(input)?;
        let market = if source["kind"] == "custom" {
            None
        } else {
            Some(crate::runtime::signal_market(&path, &source, follow)?)
        };
        Ok::<_, crate::runtime::Error>((source, market))
    })
    .await?
    .map_err(|e| Error::invalid(*e.details))?;
    let kind = source["kind"].as_str().unwrap();
    super::select_request(market.as_ref().and_then(|(id, _, _)| *id).unwrap_or(0));
    trace!(symbols = symbols.len());
    let quotes = if let Some((id, plugin, config)) = market {
        let op = if kind == "broker" {
            "signal_quotes"
        } else {
            "quotes"
        };
        let request = json!({"op":op,"broker_type":plugin.id(),"config":config,"symbols":symbols,"timeout":5.0,"allow_partial":kind=="gm"});
        app.query_plugin(id, request).await?
    } else {
        app.python
            .call(
                "custom_quotes",
                json!({"code":source["code"],"symbols":symbols}),
            )
            .await?
    };
    let missing = match kind {
        "broker" => "交易接口未返回该标的行情",
        "gm" => "掘金未返回该标的行情",
        "tushare" => "Tushare 暂无行情",
        "custom" => "行情函数未返回该标的行情",
        _ => "未返回该合约行情",
    };
    let items: Vec<_> = symbols
        .into_iter()
        .map(|symbol| {
            let quote = quotes.get(&symbol).map(|q| {
                json!({
                    "last_price": q["last_price"], "timestamp": q["timestamp"],
                    "bids": q["bids"], "asks": q["asks"]
                })
            });
            let error = quote.is_none().then_some(missing);
            json!({"symbol":symbol,"quote":quote,"error":error})
        })
        .collect();
    let received = items.iter().filter(|item| !item["quote"].is_null()).count();
    // @trace 共请求 {total} 个标的，收到 {received} 份报价
    trace!(total = items.len(), received);
    Ok(Json(json!({"items":items})))
}
