//! 合约查询按账户的当前配置绑定已有会话，仅独立行情源调用 Python 插件。
use super::{App, Error, Params, Result};
use crate::supervisor::server::params::Input;
use crate::{
    instrument,
    pb::{Quotes, Rates, Symbol, Symbols},
    supervisor::{catalog, Process},
};
use axile_storage::{
    account,
    instrument_catalog::{self, rules, securities},
};
use axum::{
    extract::{Path, State},
    http::header,
    response::IntoResponse,
    routing::{delete, get, post, put},
    Json, Router,
};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::{collections::HashSet, time::Duration};
use tonic::{Code, Status};

pub(super) fn routes() -> Router<App> {
    let catalog = Router::new()
        .route("/securities", get(security_list))
        .route("/securities/download", post(download_securities))
        .route("/securities/lookup", post(security_lookup))
        .route("/securities/{symbol}", delete(delete_security))
        .route("/products", get(|| async { Json(instrument::products()) }))
        .route("/entries", get(entries))
        .route("/entries/{exchange}/{symbol}", delete(delete_entry))
        .route("/download", post(download))
        .route("/search", get(search))
        .route("/product-rules", get(product_rules))
        .route("/product-rules/{code}", put(edit_rule))
        .route("/product-rules/{code}/download", post(download_rule));
    Router::new()
        .nest("/instrument-catalog", catalog)
        .route("/market-data/accounts/{account_id}/quotes", post(quotes))
}

async fn security_list(State(app): State<App>, q: Params) -> Result<Json<Value>> {
    let search = q.get("search").unwrap_or_default().trim().to_owned();
    if search.chars().count() > 96 {
        return Err(Error::invalid("搜索内容最多 96 个字符"));
    }
    let page = q.int("page", 1, 1, i64::MAX)?;
    app.db(move |path| securities::list(path, &search, page))
        .await
        .map(Json)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SecurityLookup {
    symbols: Vec<String>,
}

async fn security_lookup(
    State(app): State<App>,
    Input(SecurityLookup { symbols }): Input<SecurityLookup>,
) -> Result<Json<Value>> {
    if symbols.len() > 1000 || symbols.iter().any(|s| s.len() > 96) {
        return Err(Error::invalid("证券查询范围过大"));
    }
    let result = app
        .db(move |path| securities::lookup(path, &symbols))
        .await?;
    Ok(Json(json!(result)))
}

async fn delete_security(
    State(app): State<App>,
    Path(symbol): Path<String>,
) -> Result<Json<Value>> {
    let removed = app
        .db(move |path| securities::delete(path, &symbol))
        .await?;
    Ok(Json(json!({"deleted":removed})))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SecuritySource {
    account_id: i64,
}

async fn download_securities(
    State(app): State<App>,
    Input(body): Input<SecuritySource>,
) -> Result<Json<Value>> {
    let account = app.account(body.account_id).await?;
    let config = &account["account_config"];
    let source = match account["broker_type"].as_str() {
        Some("gm") => config,
        Some("rebalance_signal") if config["quote_source"]["kind"] == "gm" => {
            &config["quote_source"]
        }
        _ => return Err(Error::invalid("请选择使用掘金行情的账户")),
    };
    let mut market = json!({});
    for key in ["token", "connection_mode", "serv_addr", "terminal_path"] {
        if let Some(v) = source.get(key) {
            market[key] = v.clone();
        }
    }
    let data = app
        .query_plugin(
            None,
            json!({"broker_type":"gm","op":"securities","config":market}),
        )
        .await?;
    let rows: Vec<securities::Security> =
        serde_json::from_value(data).map_err(|_| Error::invalid("掘金返回的证券资料不完整"))?;
    if rows.is_empty() {
        return Err(Error::invalid("掘金未返回证券资料，已保留原有数据"));
    }
    let count = app.db(move |path| securities::save(path, &rows)).await?;
    Ok(Json(json!({"count":count})))
}

async fn entries(State(app): State<App>, q: Params) -> Result<Json<Value>> {
    let search = q.get("search").unwrap_or_default();
    if search.chars().count() > 96 {
        return Err(Error::invalid("搜索内容最多 96 个字符"));
    }
    let page = q.int("page", 1, 1, i64::MAX)?;
    Ok(Json(
        app.operation(
            instrument_catalog::list,
            json!({"search":search.trim(),"page":page}),
        )
        .await?,
    ))
}

async fn delete_entry(
    State(app): State<App>,
    Path((exchange, symbol)): Path<(String, String)>,
) -> Result<Json<Value>> {
    if !instrument::FUTURES_EXCHANGES.contains(&exchange.as_str()) {
        return Err(Error::invalid("不支持的交易所代码"));
    }
    if !(1..=96).contains(&symbol.len())
        || !symbol
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_ .&+-".contains(&b))
    {
        return Err(Error::invalid("无效的合约代码"));
    }
    let deleted = app
        .db(move |path| instrument_catalog::delete(path, &exchange, &symbol))
        .await?;
    Ok(Json(json!({"deleted":deleted})))
}

async fn search(State(app): State<App>, q: Params) -> Result<Json<Value>> {
    let prefix = q.required("prefix")?.to_owned();
    if !(1..=32).contains(&prefix.len())
        || !prefix.as_bytes()[0].is_ascii_alphabetic()
        || !prefix.bytes().all(|b| b.is_ascii_alphanumeric())
    {
        return Err(Error::invalid("合约前缀须以字母开头，最多 32 个字母或数字"));
    }
    Ok(Json(
        app.db(move |path| instrument_catalog::search(path, &prefix, &instrument::catalog_date()))
            .await?,
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Download {
    source: String,
    products: Vec<String>,
    account_id: i64,
}

async fn source_account(app: &App, id: i64, source: &str) -> Result<Value> {
    let account = app
        .operation(account::account_get, json!({"account_id":id}))
        .await?;
    if account["broker_type"] != source || !account["archived_at"].is_null() {
        return Err(Error::invalid(format!("请选择有效的 {source} 账户")));
    }
    Ok(account)
}

async fn download(State(app): State<App>, Input(body): Input<Download>) -> Result<Json<Value>> {
    if body.account_id <= 0
        || app.plugins().await?["futures"][&body.source] != true
        || !(1..=8).contains(&body.products.len())
    {
        return Err(Error::invalid("请选择期货账户和 1 至 8 个品种"));
    }
    let account = source_account(&app, body.account_id, &body.source).await?;
    let keys = instrument::product_keys(body.products).map_err(Error::invalid)?;
    let manager = app.manager()?;
    let key = account::config_key(&body.source, &account["account_config"])?;
    let process = manager
        .existing((body.account_id, key))
        .map_err(|_| Error::new(409, "请先连接所选账户"))?;
    let result = catalog::download_products(&process, keys, manager.catalog_timeout)
        .await
        .map_err(|e| {
            if Error::disconnected(&e).is_some() {
                Error::new(409, "请先连接所选账户")
            } else {
                Error::new(503, "柜台合约资料下载失败")
            }
        })?;
    result
        .map(Json)
        .ok_or_else(|| Error::new(404, "所选品种没有返回有效的在市期货规格"))
}

async fn product_rules(State(app): State<App>) -> Result<Json<Value>> {
    let path = app.database()?;
    let rows = tokio::task::spawn_blocking(move || rules::saved(&path))
        .await?
        .map_err(Error::internal)?;
    Ok(Json(rows))
}

async fn save_rule(
    app: &App,
    key: String,
    values: Value,
    source: String,
    sample: Option<String>,
) -> Result<Json<Value>> {
    let path = app.database()?;
    let row = app
        .jobs
        .in_flight
        .spawn_blocking(move || {
            rules::save(
                &path,
                &key,
                values,
                &source,
                sample.as_deref(),
                instrument::catalog_now().to_rfc3339(),
            )
        })
        .await?
        .map_err(|e| Error::invalid(e.to_string()))?;
    Ok(Json(row))
}

async fn edit_rule(
    State(app): State<App>,
    Path(code): Path<String>,
    Input(values): Input<Value>,
) -> Result<Json<Value>> {
    let mut keys = instrument::product_keys(vec![code]).map_err(Error::invalid)?;
    save_rule(&app, keys.remove(0), values, "手动修改".into(), None).await
}

fn rule_error(e: Status) -> Error {
    if Error::disconnected(&e).is_some() {
        Error::new(409, "CTP 账户尚未连接，请先连接账户")
    } else {
        Error::new(503, "CTP 柜台查询失败，请检查账户连接后重试")
    }
}

async fn download_rule(
    State(app): State<App>,
    Path(code): Path<String>,
    q: Params,
) -> Result<Json<Value>> {
    let id = q
        .required("account_id")?
        .parse()
        .map_err(|_| Error::invalid("无效账户 ID"))?;
    let account = source_account(&app, id, "ctp").await?;
    let _guard = app
        .try_refresh(Some(id), None)
        .await?
        .ok_or_else(|| Error::new(409, "来源账户正在执行或查询"))?;
    let manager = app.manager()?;
    let mut keys = instrument::product_keys(vec![code]).map_err(Error::invalid)?;
    let key = account::config_key("ctp", &account["account_config"])?;
    let process = manager.existing((id, key)).map_err(rule_error)?;
    let reply = catalog::products(&process, keys.clone(), false, manager.catalog_timeout)
        .await
        .map_err(rule_error)?;
    let latest = reply
        .rows
        .into_iter()
        .filter(|r| !r.expiry.is_empty())
        .max_by(|a, b| (&a.expiry, &a.symbol).cmp(&(&b.expiry, &b.symbol)))
        .ok_or_else(|| Error::new(404, "没有在市期货合约"))?;
    let rates: Rates = process
        .call(
            "GetSignalRates",
            Symbol {
                symbol: latest.symbol.clone(),
            },
            Some(Duration::from_secs(30)),
        )
        .await
        .map_err(rule_error)?;
    let mut fields: Value = serde_json::to_value(rates)
        .map_err(|_| Error::new(503, "CTP 柜台查询失败，请检查账户连接后重试"))?;
    fields["volume_multiple"] = json!(latest.multiplier);
    fields["tick"] = json!(latest.tick);
    let source = format!("{} (#{id})", account["name"].as_str().unwrap_or_default());
    save_rule(&app, keys.remove(0), fields, source, Some(latest.symbol)).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct QuoteRequest {
    symbols: Vec<String>,
    #[serde(default = "default_timeout")]
    timeout_seconds: f64,
    #[serde(default)]
    allow_stale: bool,
}

fn default_timeout() -> f64 {
    5.0
}

impl QuoteRequest {
    fn validate(&self) -> Result<()> {
        if !(1..=50).contains(&self.symbols.len())
            || self.symbols.iter().any(|s| s.chars().count() > 80)
        {
            return Err(Error::invalid(
                "每次查询 1 至 50 个合约，代码最多 80 个字符",
            ));
        }
        let mut seen = HashSet::new();
        if self
            .symbols
            .iter()
            .any(|s| s.is_empty() || s.trim() != s || !seen.insert(s))
        {
            return Err(Error::invalid("合约代码须非空、不重复，并且不能带首尾空白"));
        }
        if !(self.timeout_seconds > 0. && self.timeout_seconds <= 15.) {
            return Err(Error::invalid("超时时间必须大于 0 且不超过 15 秒"));
        }
        Ok(())
    }
}

async fn valuation_quotes(
    process: &Process,
    symbols: &[String],
    timeout: Duration,
) -> Result<Map<String, Value>> {
    let result = process
        .call::<Quotes>(
            "GetValuationQuotes",
            Symbols {
                symbols: symbols.to_owned(),
            },
            Some(timeout),
        )
        .await;
    match result {
        Ok(reply) => Ok(reply
            .quotes
            .into_iter()
            .map(|(name, quote)| (name, quote.into_price().payload()))
            .collect()),
        Err(e) if Error::disconnected(&e).is_some() => Ok(Map::new()),
        Err(e) if e.code() == Code::DeadlineExceeded => Err(Error::new(504, e.message())),
        Err(e) => Err(Error::new(502, e.message())),
    }
}

async fn quotes(
    State(app): State<App>,
    Path(id): Path<i64>,
    Input(body): Input<QuoteRequest>,
) -> Result<impl IntoResponse> {
    body.validate()?;
    let account = app.account(id).await?;
    if !account["archived_at"].is_null() {
        return Err(Error::new(409, "账户已归档，请先恢复"));
    }
    let broker = account["broker_type"].as_str().unwrap_or_default();
    let config = &account["account_config"];
    let timeout = Duration::from_secs_f64(body.timeout_seconds);
    let manager = app.manager()?;
    let mut rows = Map::new();
    let plugin = tokio::task::spawn_blocking({
        let broker = broker.to_owned();
        move || crate::broker_registry::resolve(&broker)
    })
    .await?
    .map_err(|e| Error::invalid(*e.details))?;
    if body.allow_stale && plugin.reference_quotes() {
        if let Ok(process) = manager.existing((id, account::config_key(broker, config)?)) {
            rows = valuation_quotes(&process, &body.symbols, timeout).await?;
        }
    }
    let missing: Vec<_> = body
        .symbols
        .iter()
        .filter(|s| !rows.contains_key(*s))
        .collect();
    if !missing.is_empty() {
        let data = app.query_plugin(Some(id), json!({
            "op":"quotes","broker_type":broker, "config":config, "symbols":missing, "timeout":body.timeout_seconds
        })).await?;
        rows.extend(serde_json::from_value::<Map<String, Value>>(data).map_err(Error::internal)?);
    }
    if plugin.reference_quotes()
        && crate::instrument::is_domestic_future(
            plugin.manifest["instrument_kind"].as_str().unwrap(),
        )
    {
        let process = manager
            .existing((id, account::config_key(broker, config)?))
            .ok();
        catalog::enrich(
            app.database()?,
            process.as_deref(),
            &mut rows,
            tokio::time::Instant::now() + timeout,
        )
        .await?;
    }
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        Json(json!({"data":rows})),
    ))
}
