//! 分析任务单消费者。读请求与归档修正共用账户进程的事实版本和提交逻辑。
use crate::supervisor::server::params::Input;
use std::{
    collections::{BTreeSet, HashMap},
    sync::{Arc, Mutex},
    time::Duration,
};

use axile_accounting::calendar::is_trading_day;
use axile_storage::{
    account as db, analysis_queue as queue,
    error::AnalysisError,
    replay::ENGINE_VERSION,
    server::{analysis_update, commit_confirmed, LOGIC_VERSION},
};
use axum::{
    extract::{Path, State},
    http::{header, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use chrono::NaiveDate;
use serde_json::{json, Value};
use tokio::{task::JoinHandle, time::sleep};

use super::{
    now,
    settlement::{
        income_operation, local_statement_days, preview_income, query_settlement_statement,
    },
    App, Error, Params, Result,
};
use crate::{
    pb::{Empty, HistoryRequest, Trades},
    runtime::{clock::local, history::Repair, id as new_id},
    supervisor::now_us,
};

fn seconds() -> f64 {
    now_us() as f64 / 1_000_000.
}

fn run_once(path: &str) -> std::result::Result<Option<Duration>, AnalysisError> {
    let token = new_id();
    let Some(job) = queue::claim(path, seconds(), &token)? else {
        return Ok(
            queue::next_retry(path)?.map(|due| Duration::from_secs_f64((due - seconds()).max(0.)))
        );
    };
    let id = job["account_id"].as_i64().unwrap();
    let version = job["source_version"].as_i64().unwrap();
    let request = json!({
        "account_id": id, "expected_source_version": version, "claim_token": token,
        "computed_at": now(),
    });
    crate::runtime::trace::Operation::start(id, "analysis").run(|| {
        // The queue claim token authorizes a commit. It must not be recorded.
        // @trace 开始更新绩效分析，数据版本 {version}
        trace!(version);
        match analysis_update(path, &request) {
            Ok(result) if result["updated"] == true => {
                // @trace 已更新绩效分析
                trace!();
            }
            Ok(_) => queue::release(path, id, version, &token)?,
            Err(_) => {
                // 可能在提交后丢失回执，不能把已发布的结果重新标为失败。
                let confirmed = commit_confirmed(
                    path,
                    &json!({
                        "account_id":id, "source_version":version,
                        "logic_version":LOGIC_VERSION, "engine_version":ENGINE_VERSION,
                    }),
                )?;
                if confirmed != true {
                    // @trace 绩效分析失败
                    trace!();
                    queue::fail(path, id, version, &token, seconds())?;
                }
            }
        }
        Ok(Some(Duration::ZERO))
    })
}

pub(super) async fn start(app: &App) -> Result<JoinHandle<()>> {
    app.db(|path| queue::recover(path, LOGIC_VERSION, ENGINE_VERSION))
        .await?;
    let app = app.clone();
    Ok(tokio::spawn(async move {
        while !app.stop.is_cancelled() {
            // 退出时等待已领取的计算完成，数据库不能先关闭。
            let delay = match app.db(run_once).await {
                Ok(Some(Duration::ZERO)) => continue,
                Ok(delay) => delay,
                Err(_) => {
                    // @trace 读取绩效队列失败
                    trace!();
                    Some(Duration::from_secs(5))
                }
            };
            tokio::select! {
                _ = app.stop.cancelled() => break,
                _ = app.jobs.analysis.notified() => (),
                _ = sleep(delay.unwrap_or_default()), if delay.is_some() => (),
            }
        }
    }))
}

pub(super) fn routes() -> Router<App> {
    Router::new()
        .route("/account/analysis/{account_id}", get(chart))
        .route("/account/analysis/{account_id}/status", get(status))
        .route("/account/analysis/{account_id}/refresh", post(refresh))
        .route("/account/analysis/{account_id}/costs", get(costs))
        .route("/account/analysis/{account_id}/inputs", get(inputs))
        .route(
            "/account/analysis/{account_id}/execution/{record_id}",
            get(detail),
        )
        .route("/account/analysis/{account_id}/repairs", get(repairs))
        .route(
            "/account/analysis/{account_id}/settlement-preview",
            post(settlement_preview),
        )
        .route(
            "/account/analysis/{account_id}/trade-candidates",
            post(trade_candidates),
        )
        .route("/account/analysis/{account_id}/quotes", post(save_quotes))
}

fn analysis_error(error: AnalysisError) -> Error {
    let status = match error.code.as_str() {
        "ACCOUNT_NOT_FOUND" | "EXECUTION_NOT_FOUND" => 404,
        "ANALYSIS_VERSION_CHANGED" | "ACCOUNT_CONFLICT" | "ACCOUNT_BUSY" | "ANALYSIS_PENDING" => {
            409
        }
        "INVALID_REQUEST" => 422,
        "ANALYSIS_INPUT_LIMIT" => 413,
        _ => 503,
    };
    Error::new(status, json!({"code":error.code,"message":error.error}))
}

async fn query(app: &App, id: i64, command: &str, mut data: Value) -> Result<Value> {
    if id <= 0 {
        return Err(Error::invalid("账户 ID 必须为正整数"));
    }
    data["account_id"] = json!(id);
    data["command"] = json!(command);
    app.db(move |path| Ok(db::analysis_query(path, &data)))
        .await?
        .map_err(analysis_error)
}

async fn status(State(app): State<App>, Path(id): Path<i64>) -> Result<Json<Value>> {
    query(&app, id, "status", json!({})).await.map(Json)
}

async fn refresh(State(app): State<App>, Path(id): Path<i64>) -> Result<impl IntoResponse> {
    query(&app, id, "status", json!({})).await?;
    app.db(move |path| queue::enqueue(path, id, true)).await?;
    Ok((
        StatusCode::ACCEPTED,
        Json(json!({"status":"pending","account_id":id})),
    ))
}

fn validate_window(version: &str, range: &str) -> Result<()> {
    if version.is_empty() || version.len() > 19 || !version.bytes().all(|c| c.is_ascii_digit()) {
        return Err(Error::invalid("绩效版本无效"));
    }
    if !matches!(range, "30" | "90" | "all") {
        return Err(Error::invalid("绩效区间无效"));
    }
    Ok(())
}

fn range(q: &Params) -> Result<Value> {
    let version = q.required("version")?;
    let range = q.get("range").unwrap_or("all");
    validate_window(version, range)?;
    Ok(json!({"version":version,"range":range}))
}

async fn chart(State(app): State<App>, Path(id): Path<i64>, q: Params) -> Result<Json<Value>> {
    q.only(&["version", "range"])?;
    let mut request = range(&q)?;
    request["markets"] = app.plugins().await?["markets"].clone();
    query(&app, id, "chart", request).await.map(Json)
}

fn date(day: &str) -> Result<NaiveDate> {
    day.parse::<NaiveDate>()
        .ok()
        .filter(|d| day.len() == 10 && !day.starts_with("0000-") && d.to_string() == day)
        .ok_or_else(|| Error::invalid("day must be YYYY-MM-DD"))
}

fn selection(q: &Params) -> Result<Value> {
    let mut request = range(q)?;
    if let Some(cursor) = q.get("cursor") {
        if cursor.chars().count() > 1024 {
            return Err(Error::invalid("游标过长"));
        }
        request["cursor"] = json!(cursor);
    }
    if let Some(day) = q.get("day") {
        date(day)?;
        request["day"] = json!(day);
    }
    if let Some(record) = q.optional_int("record_id", 1, i64::MAX)? {
        request["record_id"] = json!(record);
    }
    if q.get("start").is_some() || q.get("end").is_some() {
        if q.get("day").is_some() {
            return Err(Error::invalid("day and interval cannot be combined"));
        }
        let bound = |name| {
            q.required(name)?
                .parse::<f64>()
                .ok()
                .filter(|n| n.is_finite())
                .ok_or_else(|| Error::invalid(format!("{name} 必须是有限数值")))
        };
        let (start, end) = (bound("start")?, bound("end")?);
        if start >= end {
            return Err(Error::invalid(
                "start and end must define a nonempty interval",
            ));
        }
        request["start"] = json!(start);
        request["end"] = json!(end);
    }
    Ok(request)
}

async fn costs(State(app): State<App>, Path(id): Path<i64>, q: Params) -> Result<Json<Value>> {
    q.only(&[
        "version",
        "range",
        "cursor",
        "start",
        "end",
        "day",
        "record_id",
        "dimension",
        "sort",
        "symbol",
        "symbol_search",
        "side",
        "limit",
    ])?;
    let mut request = selection(&q)?;
    let dimension = q.get("dimension").unwrap_or("execution");
    let sort = q.get("sort").unwrap_or("time");
    if !matches!(dimension, "execution" | "symbol" | "trade" | "summary")
        || !matches!(sort, "time" | "cost")
        || !matches!(q.get("side"), None | Some("buy" | "sell" | "none"))
    {
        return Err(Error::invalid("无效的成本筛选条件"));
    }
    request["dimension"] = json!(dimension);
    request["sort"] = json!(sort);
    request["limit"] = json!(q.int("limit", 20, 1, 100)?);
    for key in ["symbol", "symbol_search", "side"] {
        if let Some(value) = q.get(key) {
            request[key] = json!(value);
        }
    }
    query(&app, id, "costs", request).await.map(Json)
}

async fn inputs(State(app): State<App>, Path(id): Path<i64>, q: Params) -> Result<Json<Value>> {
    q.only(&[
        "version",
        "range",
        "cursor",
        "start",
        "end",
        "day",
        "record_id",
        "kind",
    ])?;
    let mut request = selection(&q)?;
    let kind = q.get("kind").unwrap_or("costs");
    if !matches!(kind, "costs" | "fees") {
        return Err(Error::invalid("无效的试算类型"));
    }
    if kind == "fees"
        && ["day", "start", "end", "record_id"]
            .iter()
            .any(|key| q.get(key).is_some())
    {
        return Err(Error::invalid("fee inputs require the complete window"));
    }
    request["kind"] = json!(kind);
    query(&app, id, "inputs", request).await.map(Json)
}

async fn detail(
    State(app): State<App>,
    Path((id, record)): Path<(i64, i64)>,
    q: Params,
) -> Result<Json<Value>> {
    q.only(&["version", "range", "limit", "offset"])?;
    if record <= 0 {
        return Err(Error::invalid("执行记录 ID 必须为正整数"));
    }
    let mut request = range(&q)?;
    request["record_id"] = json!(record);
    request["limit"] = json!(q.int("limit", 200, 1, 500)?);
    request["offset"] = json!(q.int("offset", 0, 0, i64::MAX)?);
    query(&app, id, "detail", request).await.map(Json)
}

#[derive(Default)]
pub(super) struct Repairs {
    statements: Mutex<HashMap<i64, Arc<Preview>>>,
    archived: Mutex<HashMap<i64, Repair>>,
}

struct Preview {
    id: String,
    window: Value,
    days: BTreeSet<String>,
    key: String,
    currency: Option<String>,
}

fn config_key(account: &Value) -> Result<String> {
    Ok(db::config_key(
        account["broker_type"].as_str().unwrap(),
        &account["account_config"],
    )?)
}

async fn stage(app: &App, account: &Value, reset: bool, data: Value) -> Result<()> {
    let id = account["id"].as_i64().unwrap();
    if !account["archived_at"].is_null() {
        return app
            .repairs
            .archived
            .lock()
            .unwrap()
            .entry(id)
            .or_default()
            .stage(data)
            .map_err(|e| Error::invalid(e.message));
    }
    let manager = app.manager()?;
    let process = if reset {
        // 只读窗口不应启动账户进程。
        let Some(active) = manager.current(id) else {
            return Ok(());
        };
        active
    } else {
        manager.resolve(id, true).await?
    };
    process
        .call::<Empty>(
            "StageCorrections",
            HistoryRequest {
                preview: Some(serde_json::from_value(data)?),
            },
            Some(Duration::from_secs(30)),
        )
        .await?;
    Ok(())
}

fn supports_history(descriptor: &Value, kind: &str) -> bool {
    descriptor["history_repair"]
        .as_array()
        .is_some_and(|kinds| kinds.iter().any(|value| value == kind))
}

pub(super) async fn supplement_rates(
    app: &App,
    account: &Value,
    items: &mut [Value],
    currency: &str,
) -> Result<()> {
    let broker = account["broker_type"].as_str().unwrap();
    if !supports_history(&app.plugins().await?["brokers"][broker], "quotes") {
        return Ok(());
    }
    // 只使用观察时点之前已经结束的分钟，按来源币种去重后一次查询。
    let close = |row: &Value| row["time_us"].as_i64().unwrap().div_euclid(60_000_000) * 60_000 - 1;
    let mut closes = HashMap::<&str, BTreeSet<i64>>::new();
    for row in items.iter().filter(|row| row["needs_rate"] == true) {
        closes
            .entry(row["currency"].as_str().unwrap())
            .or_default()
            .insert(close(row));
    }
    if closes.is_empty() {
        return Ok(());
    }
    let rates = app.query_plugin(account["id"].as_i64(),
        json!({"op":"history","broker_type":broker, "account_config":account["account_config"], "closes":closes, "currency":currency}),
    ).await?;
    for item in items.iter_mut().filter(|row| row["needs_rate"] == true) {
        item.as_object_mut().unwrap().remove("needs_rate");
        let at = close(item);
        let source = item["currency"].as_str().unwrap();
        if let Some(rate) = rates[source][at.to_string()].as_f64() {
            if (rate * item["amount"].as_f64().unwrap()).is_finite() {
                item["rate"] = json!(rate);
                item["rate_at_us"] = json!(at * 1000);
                item["rate_source"] = json!("spot_close");
                item["status"] = json!("可采用");
                item["selectable"] = json!(true);
                item["conflict"] = json!(false);
            }
        }
    }
    Ok(())
}

async fn repairs(State(app): State<App>, Path(id): Path<i64>, q: Params) -> Result<Json<Value>> {
    q.only(&["view", "version", "range"])?;
    let window = range(&q)?;
    let view = q.get("view").unwrap_or("all");
    if !matches!(view, "rows" | "all" | "initial") {
        return Err(Error::invalid("无效的修复视图"));
    }
    if view == "rows" {
        let mut details = query(&app, id, "repairs", window).await?;
        return Ok(Json(json!({"rows":details["rows"].take()})));
    }
    if id <= 0 {
        return Err(Error::invalid("账户 ID 必须为正整数"));
    }
    let account = app.account(id).await?;
    let broker = account["broker_type"].as_str().unwrap();
    let descriptor = &app.plugins().await?["brokers"][broker];
    let currency = supports_history(descriptor, "income")
        .then(|| descriptor["currency"].as_str().unwrap().to_owned());
    let archived = !account["archived_at"].is_null();
    let mut data = if !archived && view == "initial" && currency.is_some() {
        json!({"rows":[],"trades":null,"deferred":true})
    } else {
        query(&app, id, "repairs", window.clone()).await?
    };
    let fields = data.as_object_mut().unwrap();
    fields.remove("broker_type");
    let start = fields.remove("settlement_start");
    data["settlement_days"] = json!([]);
    if descriptor.is_null() || data["trades"].is_null() && currency.is_none() {
        return Ok(Json(data));
    }
    if archived {
        data["statement_requires_restore"] = json!(true);
        return Ok(Json(data));
    }
    let key = config_key(&account)?;
    let mut days = BTreeSet::new();
    if currency.is_some() {
        data["income_statement"] = json!(true);
        let scope = income_operation(&app, id, &key, "scope", window.clone()).await?;
        if scope.is_null() {
            return Ok(Json(data));
        }
        let window = app
            .query_plugin(Some(id), json!({"op":"income","broker_type":broker}))
            .await?;
        let earliest = date(window["first"].as_str().unwrap_or_default())?;
        let today = date(window["today"].as_str().unwrap_or_default())?;
        let first = date(scope["first"].as_str().unwrap())?.max(earliest);
        let last = date(scope["last"].as_str().unwrap())?.min(today.pred_opt().unwrap());
        days.extend(
            first
                .iter_days()
                .take_while(|d| *d <= last)
                .map(|d| d.to_string()),
        );
        let last = last.to_string();
        let saved: Vec<_> = scope["days"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|row| row["day"].as_str())
            .filter(|day| *day <= last.as_str())
            .collect();
        days.extend(saved.iter().map(|s| s.to_string()));
        data["local_days"] = json!(saved);
        data["remote_start"] = json!(first.to_string());
    } else {
        // 停止执行后仍可能有柜台成交，结算单取至今天。
        let today = local(now_us()).date_naive();
        let first = date(start.as_ref().and_then(Value::as_str).unwrap())?;
        days.extend(
            first
                .iter_days()
                .take_while(|day| *day <= today)
                .filter(|day| is_trading_day(*day) == Some(true))
                .map(|day| day.to_string()),
        );
        data["local_days"] = json!(local_statement_days(&app, &account).await?.0);
    }
    data["settlement_days"] = json!(days.iter().rev().collect::<Vec<_>>());
    let preview = Arc::new(Preview {
        id: new_id(),
        window,
        days,
        key,
        currency,
    });
    data["preview_id"] = json!(preview.id);
    app.repairs
        .statements
        .lock()
        .unwrap()
        .insert(id, preview.clone());
    let mut request = preview.window.clone();
    request["preview_id"] = json!(preview.id);
    request["config_key"] = json!(preview.key);
    request["items"] = json!([]);
    stage(&app, &account, true, request).await?;
    Ok(Json(data))
}

fn selection_request(id: i64, body: &mut Value, extra: &[&str]) -> Result<()> {
    let Some(fields) = body.as_object() else {
        return Err(Error::invalid("无效的修复请求"));
    };
    if id <= 0
        || fields.keys().any(|key| {
            !matches!(key.as_str(), "version" | "range") && !extra.contains(&key.as_str())
        })
    {
        return Err(Error::invalid("无效的修复请求"));
    }
    if !fields.contains_key("range") {
        body["range"] = json!("all");
    }
    validate_window(
        body["version"].as_str().unwrap_or_default(),
        body["range"].as_str().unwrap_or_default(),
    )
}

fn active_preview(app: &App, id: i64, body: &Value) -> Result<Arc<Preview>> {
    app.repairs
        .statements
        .lock()
        .unwrap()
        .get(&id)
        .filter(|p| {
            body["preview_id"] == p.id
                && body["version"] == p.window["version"]
                && body["range"] == p.window["range"]
        })
        .cloned()
        .ok_or_else(|| Error::new(409, "结算单预览已变化，请重新打开修复弹窗"))
}

async fn settlement_preview(
    State(app): State<App>,
    Path(id): Path<i64>,
    Input(mut body): Input<Value>,
) -> Result<Response> {
    selection_request(
        id,
        &mut body,
        &["day", "preview_id", "refresh", "automatic"],
    )?;
    let day = date(body["day"].as_str().unwrap_or_default())?;
    if !body["preview_id"].is_string() {
        return Err(Error::invalid("缺少预览编号"));
    }
    for key in ["refresh", "automatic"] {
        if body.get(key).is_none() {
            body[key] = json!(false);
        }
        if !body[key].is_boolean() {
            return Err(Error::invalid("无效的修复参数"));
        }
    }
    let preview = active_preview(&app, id, &body)?;
    if !preview.days.contains(&day.to_string()) {
        return Err(Error::invalid("交易日不在当前绩效范围"));
    }
    let account = app.account(id).await?;
    let data = if let Some(currency) = &preview.currency {
        if config_key(&account)? != preview.key {
            return Err(Error::new(409, "账户配置已变化，请重新核对"));
        }
        let mut data = preview_income(&app, &account, &preview.key, currency, &body).await?;
        let mut entries = data["items"].take();
        let mut selected = Vec::new();
        for item in entries.as_array_mut().unwrap() {
            item["id"] = json!(new_id());
            let manual_only = item["entry_type"] == "flow" || item["undo"] == true;
            if (body["automatic"] != true || !manual_only)
                && (item["selectable"] == true || item["undo"] == true)
            {
                selected.push(item.clone());
            }
            item.as_object_mut().unwrap().remove("saved");
        }
        body["items"] = Value::Array(selected);
        data["items"] = json!([]);
        data["income"] = entries;
        data
    } else {
        let statement = query_settlement_statement(&app, id, Some(day), false).await?;
        let docs = statement["documents"].as_array().unwrap();
        if docs.is_empty() {
            return Ok((
                [(header::CACHE_CONTROL, "no-store")],
                Json(json!({"found":false,"items":[],"conflicts":0})),
            )
                .into_response());
        }
        if docs.len() != 1 || docs[0]["trading_day"] != day.format("%Y%m%d").to_string() {
            return Err(Error::invalid("无法确定当日结算单"));
        }
        let doc = &docs[0];
        if doc.get("downloaded_at_us").is_none() {
            return Err(Error::invalid("仅支持已归档的人民币结算单"));
        }
        let mut request = preview.window.clone();
        request["day"] = body["day"].clone();
        for key in ["downloaded_at_us", "currency", "content"] {
            request[key] = doc[key].clone();
        }
        let mut data = query(&app, id, "settlement_preview", request).await?;
        for item in data["items"].as_array_mut().unwrap() {
            item["id"] = json!(new_id());
        }
        body["items"] = data["items"].clone();
        data["found"] = json!(true);
        data
    };
    active_preview(&app, id, &body)?;
    body["config_key"] = json!(preview.key);
    stage(&app, &account, false, body).await?;
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(data)).into_response())
}

async fn trade_candidates(
    State(app): State<App>,
    Path(id): Path<i64>,
    Input(mut body): Input<Value>,
) -> Result<Json<Value>> {
    selection_request(id, &mut body, &[])?;
    let account = app.account(id).await?;
    if account["broker_type"] != "ctp" {
        return Err(Error::invalid("仅 CTP 支持查询柜台成交"));
    }
    let unavailable = |_| Error::new(502, "柜台成交查询失败，请检查账户连接及合约资料");
    let process = app
        .manager()?
        .existing((id, config_key(&account)?))
        .map_err(unavailable)?;
    let trades: Trades = process
        .call("GetRepairTrades", Empty {}, Some(Duration::from_secs(30)))
        .await
        .map_err(unavailable)?;
    let rows = serde_json::to_value(trades.rows).map_err(Error::internal)?;
    let version = body["version"].clone();
    body["trades"] = rows;
    let result = query(&app, id, "trade_candidates", body).await?;
    stage(
        &app,
        &account,
        false,
        json!({"version":version,"trades":result["trades"]}),
    )
    .await?;
    Ok(Json(result))
}

fn check_edits(body: &Value) -> Result<()> {
    if body.get("preview_id").is_some_and(|v| !v.is_string()) {
        return Err(Error::invalid("无效的预览编号"));
    }
    for key in [
        "quotes",
        "assets",
        "fees",
        "trades",
        "remove_trades",
        "settlements",
    ] {
        let Some(values) = body.get(key) else {
            continue;
        };
        let rows = values
            .as_array()
            .ok_or_else(|| Error::invalid("修正项须为列表"))?;
        for row in rows {
            let n = row.as_object().map_or(0, |obj| obj.len());
            let amount = |key: &str| row.get(key).is_some_and(|v| v.is_null() || v.is_number());
            let valid = match key {
                "quotes" => {
                    n == 3
                        && row["time"].is_string()
                        && row["symbol"].is_string()
                        && amount("price")
                        && row["price"].as_f64().is_none_or(|v| v > 0.)
                }
                "assets" => n == 2 && row["time"].is_string() && amount("total_asset"),
                "fees" => {
                    n == 3
                        && row["record_id"].is_i64()
                        && row["fee_key"].is_string()
                        && amount("amount")
                }
                _ => row.is_string(),
            };
            if !valid {
                return Err(Error::invalid(format!("无效的修正项 {key}")));
            }
        }
    }
    Ok(())
}

async fn save_quotes(
    State(app): State<App>,
    Path(id): Path<i64>,
    Input(mut body): Input<Value>,
) -> Result<impl IntoResponse> {
    selection_request(
        id,
        &mut body,
        &[
            "preview_id",
            "quotes",
            "assets",
            "fees",
            "trades",
            "remove_trades",
            "settlements",
        ],
    )?;
    check_edits(&body)?;
    let account = app.account(id).await?;
    if account["archived_at"].is_null() {
        return Err(Error::new(409, "请通过账户进程保存历史修正"));
    }
    app.repairs
        .archived
        .lock()
        .unwrap()
        .entry(id)
        .or_default()
        .selected(&mut body, now())
        .map_err(|e| {
            if e.message == "同一成交不能重复修复或同时撤销" {
                Error::invalid(e.message)
            } else {
                Error::new(409, e.message)
            }
        })?;
    body["account_id"] = json!(id);
    let result = app
        .db(move |path| Ok(db::save_corrections(path, &body)))
        .await?
        .map_err(analysis_error)?;
    Ok((StatusCode::ACCEPTED, Json(result)))
}
