//! 组合配置、试跑与目标刷新。
use crate::supervisor::server::params::Input;
use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use axile_accounting::engine::Targets;
use axile_storage::account::{
    account_target_view, append_account_target, config_key, portfolio_operation, portfolio_query,
    target_operation,
};
use axum::{
    extract::{FromRequestParts, Path, State},
    http::StatusCode,
    routing::{get, post},
    Json, Router,
};
use serde::Deserialize;
use serde_json::{json, Value};

use super::{now, App, Error, Params, Result};
use crate::pb::{Portfolio, PortfolioRequest, RebalancePlan};
use crate::supervisor::process::Process;

const LIMIT: Option<Duration> = Some(Duration::from_secs(35));

pub(super) fn routes() -> Router<App> {
    Router::new()
        .route("/portfolio/", get(list).post(create))
        .route(
            "/portfolio/{portfolio_id}",
            get(info).patch(update).delete(delete),
        )
        .route("/portfolio/{portfolio_id}/archive", post(archive))
        .route("/portfolio/{portfolio_id}/restore", post(restore))
        .route("/portfolio/{portfolio_id}/target_snapshot", get(snapshot))
        .route("/portfolio/target_snapshots", get(snapshots))
        .route(
            "/portfolio/{portfolio_id}/target_snapshot/refresh",
            post(refresh_portfolio),
        )
        .route("/portfolio/preview_symbol_controls", post(controls))
        .route("/portfolio/trial_cache/clear", post(clear_trial_cache))
        .route("/portfolio/validate_custom_calc", post(trial))
        .route("/account/{account_id}/rebalance_preview", post(preview))
        .route(
            "/account/{account_id}/target_snapshot/refresh",
            post(refresh_account),
        )
}

// 组合路径只匹配十进制 ID，其他名称留给同前缀的独立操作。
struct PortfolioId(i64);

impl FromRequestParts<App> for PortfolioId {
    type Rejection = Error;

    async fn from_request_parts(parts: &mut http::request::Parts, app: &App) -> Result<Self> {
        let Path(id) = Path::<String>::from_request_parts(parts, app)
            .await
            .map_err(|_| Error::new(404, "Not Found"))?;
        super::params::decimal_id(&id)
            .map(Self)
            .ok_or_else(|| Error::new(404, "Not Found"))
    }
}

async fn list(State(app): State<App>, q: Params) -> Result<Json<Value>> {
    let request = json!({
        "op": "list", "archived": q.boolean("archived", false)?,
        "include_archived": q.boolean("include_archived", false)?,
        "names_only": q.boolean("names_only", false)?
    });
    app.operation(portfolio_query, request).await.map(Json)
}

async fn info(State(app): State<App>, PortfolioId(id): PortfolioId) -> Result<Json<Value>> {
    app.operation(portfolio_query, json!({"op":"get","portfolio_id":id}))
        .await
        .map(Json)
}

// 列表首屏按组读取，限制每个读事务的大小，不触发计算或写入。
async fn snapshots(State(app): State<App>, q: Params) -> Result<Json<Value>> {
    q.only(&["ids"])?;
    let mut ids = Vec::new();
    for item in q.required("ids")?.split(',') {
        let id = super::params::decimal_id(item)
            .filter(|id| *id > 0)
            .ok_or_else(|| Error::invalid("组合 ID 必须为正整数"))?;
        if ids.len() >= 50 {
            return Err(Error::invalid("一次最多读取 50 个组合目标"));
        }
        ids.push(id);
    }
    app.operation(portfolio_query, json!({"op":"target_snapshots","ids":ids}))
        .await
        .map(Json)
}

async fn snapshot(State(app): State<App>, PortfolioId(id): PortfolioId) -> Result<Json<Value>> {
    app.operation(
        portfolio_query,
        json!({"op":"target_snapshot","portfolio_id":id}),
    )
    .await
    .map(Json)
}

// PATCH 需区分未提供和显式 null；只允许介绍、状态、标签清空。
async fn validate(app: &App, body: &Value, creating: bool) -> Result<()> {
    let fields = body
        .as_object()
        .ok_or_else(|| Error::invalid("组合载荷必须是对象"))?;
    let error = |name: &str, kind: &str, msg: &str| {
        Error::invalid(json!([{
            "type": kind, "loc":["body", name], "msg":msg, "input":null
        }]))
    };
    if creating {
        for name in ["name", "market", "custom_calc_py_code"] {
            if !fields.contains_key(name) {
                return Err(error(name, "missing", "缺少必填字段"));
            }
        }
    }
    for (name, value) in fields {
        match name.as_str() {
            "name" | "market" | "custom_calc_py_code" => (),
            "description" | "status" | "tag" if value.is_null() => continue,
            "description" | "status" | "tag" => (),
            _ => return Err(error(name, "extra_forbidden", "组合包含未知字段")),
        }
        let text = value
            .as_str()
            .ok_or_else(|| error(name, "value_error", "组合字段必须是文本"))?;
        if name == "custom_calc_py_code" && text.trim().is_empty() {
            return Err(error(name, "value_error", "自定义组合计算函数不能为空"));
        }
        if name == "market" && app.plugins().await?["markets"].get(text).is_none() {
            return Err(error(name, "value_error", &format!("未注册市场 '{text}'")));
        }
    }
    Ok(())
}

async fn create(
    State(app): State<App>,
    Input(mut body): Input<Value>,
) -> Result<(StatusCode, Json<Value>)> {
    validate(&app, &body, true).await?;
    let stamp = now();
    body["created_at"] = json!(stamp);
    body["updated_at"] = json!(stamp);
    let saved = app
        .operation(
            portfolio_operation,
            json!({"op":"create", "portfolio":body}),
        )
        .await?;
    Ok((StatusCode::CREATED, Json(saved)))
}

async fn update(
    State(app): State<App>,
    PortfolioId(id): PortfolioId,
    Input(body): Input<Value>,
) -> Result<Json<Value>> {
    validate(&app, &body, false).await?;
    let request = json!({"op":"update", "portfolio_id":id, "changes":body, "updated_at":now()});
    app.operation(portfolio_operation, request).await.map(Json)
}

async fn archive(State(app): State<App>, PortfolioId(id): PortfolioId) -> Result<Json<Value>> {
    app.jobs
        .in_flight
        .clone()
        .spawn(set_archived(app, id, "archive"))
        .await?
}

async fn restore(State(app): State<App>, PortfolioId(id): PortfolioId) -> Result<Json<Value>> {
    app.jobs
        .in_flight
        .clone()
        .spawn(set_archived(app, id, "restore"))
        .await?
}

async fn set_archived(app: App, id: i64, op: &str) -> Result<Json<Value>> {
    let _guard = app
        .try_refresh(None, Some(id))
        .await?
        .ok_or_else(|| Error::new(409, "组合正在刷新，请结束后再归档或恢复"))?;
    app.operation(
        portfolio_operation,
        json!({"op":op,"portfolio_id":id,"updated_at":now()}),
    )
    .await
    .map(Json)
}

async fn delete(State(app): State<App>, PortfolioId(id): PortfolioId) -> Result<Json<Value>> {
    app.operation(
        portfolio_operation,
        json!({"op":"delete","portfolio_id":id}),
    )
    .await
    .map(Json)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Controls {
    broker_type: String,
    target: BTreeMap<String, f64>,
    forbidden_symbols: HashSet<String>,
    risk_symbols: HashSet<String>,
}

async fn controls(
    State(app): State<App>,
    Input(body): Input<Controls>,
) -> Result<Json<BTreeMap<String, f64>>> {
    let plan = Targets::from((
        body.target.into_iter().collect(),
        HashSet::new(),
        body.forbidden_symbols,
        body.risk_symbols,
        app.plugins().await?["futures"][&body.broker_type] == true,
    ));
    Ok(Json(
        plan.candidates(&HashSet::new(), |_| true)
            .into_iter()
            .map(|(s, w, ..)| (s, w))
            .collect(),
    ))
}

fn existing(app: &App, account: &Value) -> Result<Arc<Process>> {
    let key = config_key(
        account["broker_type"].as_str().unwrap(),
        &account["account_config"],
    )?;
    let id = account["id"].as_i64().unwrap();
    Ok(app.manager()?.existing((id, key))?)
}

fn preview_rows(plan: &RebalancePlan) -> Result<Value> {
    let rows = &plan.rows;
    Ok(
        json!({"rows":rows, "error":(!plan.planning_error.is_empty()).then_some(&plan.planning_error)}),
    )
}

fn script_error(result: &Portfolio) -> Result<Option<Value>> {
    result
        .validation_error
        .as_ref()
        .map(serde_json::to_value)
        .transpose()
        .map_err(Error::internal)
}

async fn preview(State(app): State<App>, Path(id): Path<i64>) -> Result<Json<Value>> {
    let account = app.account(id).await?;
    if !account["archived_at"].is_null() {
        return Err(Error::new(409, "账户已归档，请先恢复"));
    }
    let plan: RebalancePlan = existing(&app, &account)?
        .call("PlanRebalance", PortfolioRequest::default(), LIMIT)
        .await
        .map_err(|e| Error::new(409, e.message()))?;
    if let Some(result) = &plan.portfolio {
        if let Some(error) = script_error(result)? {
            return Err(Error::invalid(error["message"].clone()));
        }
    }
    preview_rows(&plan).map(Json)
}

async fn refresh_portfolio(
    State(app): State<App>,
    PortfolioId(id): PortfolioId,
) -> Result<Json<Value>> {
    app.jobs
        .in_flight
        .clone()
        .spawn(refresh(app, id, false))
        .await?
}

async fn refresh_account(State(app): State<App>, Path(id): Path<i64>) -> Result<Json<Value>> {
    app.jobs
        .in_flight
        .clone()
        .spawn(refresh(app, id, true))
        .await?
}

async fn refresh(app: App, id: i64, by_account: bool) -> Result<Json<Value>> {
    let (mut request, binding, busy) = if by_account {
        (
            json!({"op":"bound_context","account_id":id}),
            "portfolio_id",
            "账户正在执行或刷新，请稍后再试",
        )
    } else {
        (
            json!({"op":"context","portfolio_id":id}),
            "account_id",
            "组合或上下文账户正在执行或刷新，请稍后再试",
        )
    };
    let first = app.operation(portfolio_operation, request.clone()).await?;
    if by_account && first["account"].is_null() {
        return Err(Error::new(404, "账户不存在"));
    }
    let (portfolio, account) = if by_account {
        let portfolio = first["portfolio_id"]
            .as_i64()
            .ok_or_else(|| Error::new(409, "账户未绑定组合"))?;
        if first["portfolio"].is_null() {
            return Err(Error::new(409, "账户绑定的组合不存在"));
        }
        (portfolio, Some(id))
    } else {
        (id, first["account_id"].as_i64())
    };
    let _guard = app
        .try_refresh(account, Some(portfolio))
        .await?
        .ok_or_else(|| Error::new(409, busy))?;
    // 等锁期间可能换绑，不能借第二个账户计算后按第一次读取的账户保存。
    request["expected_binding"] = first[binding].clone();
    let context = app.operation(portfolio_operation, request).await?;
    let account_id = account
        .ok_or_else(|| Error::invalid("保存或刷新生效目标需要真实账户，请先绑定或选择账户"))?;
    super::select_request(account_id);
    let account = &context["account"];
    let snapshot = calculate(&app, account, portfolio, by_account).await?;
    if !by_account {
        return Ok(Json(snapshot));
    }
    let view = json!({"broker_type":account["broker_type"],"account_id":account_id,
        "portfolio_id":portfolio,"snapshot_id":snapshot["id"]});
    app.operation(account_target_view, view).await.map(Json)
}

async fn calculate(
    app: &App,
    account: &Value,
    portfolio_id: i64,
    by_account: bool,
) -> Result<Value> {
    let process =
        existing(app, account).map_err(|err| calculation_error(&json!({"message":err.1})))?;
    let request = PortfolioRequest {
        portfolio_id,
        ..Default::default()
    };
    let result: Portfolio = process
        .call("CalculatePortfolio", request, LIMIT)
        .await
        .map_err(|status| calculation_error(&rpc_error(status)))?;
    if let Some(error) = script_error(&result)? {
        return Err(calculation_error(&error));
    }
    let sizing = result
        .sizing_config
        .as_ref()
        .ok_or_else(|| Error::invalid("账户进程未返回本次定量配置，请重启账户后重试"))?;
    if result.targets.len() != result.normalized_targets.len()
        || result.targets.iter().any(|(symbol, raw)| {
            !raw.is_finite()
                || !result
                    .normalized_targets
                    .get(symbol)
                    .is_some_and(|n| n.is_finite())
        })
    {
        return Err(Error::invalid("账户进程返回的组合目标不完整或含非有限数值"));
    }
    let mut fields = json!({
        "op":"append", "portfolio_id":portfolio_id, "account_id":account["id"], "source":"manual",
        "by_account":by_account, "calculated_at":now(), "target_mode":result.mode,
        "raw_weights":result.targets, "normalized_weights":result.normalized_targets
    });
    if by_account {
        fields["sizing_config"] = json!(sizing);
    }
    if !result.closed_symbols.is_empty() {
        fields["portfolio_closed_symbols"] = json!(result.closed_symbols);
    }
    if !result.reference_quotes.is_empty() {
        fields["reference_quotes"] = json!(result.reference_quotes);
    }
    let append = if by_account {
        append_account_target
    } else {
        target_operation
    };
    app.operation(append, fields).await
}

fn calculation_error(error: &Value) -> Error {
    let message = error["message"].as_str().unwrap_or_default();
    let mut detail = json!({"message":format!("自定义组合函数执行失败：{message}")});
    for field in ["error_scope", "error_line", "error_offset", "error_type"] {
        if !error[field].is_null() {
            detail[field] = error[field].clone();
        }
    }
    Error::new(400, detail)
}

fn rpc_error(status: tonic::Status) -> Value {
    let data = crate::pb::error_details(&status).unwrap_or_default();
    let msg = status.message();
    let kind = match status.code() {
        tonic::Code::DeadlineExceeded => "TimeoutError",
        tonic::Code::FailedPrecondition if data["code"].is_null() => "AccountConnectionUnavailable",
        _ => "AccountRPCError",
    };
    json!({"message":msg,"error_type":kind,"error_scope":data["error_scope"],"error_code":data["code"]})
}

#[derive(Deserialize)]
#[serde(try_from = "String")]
struct CacheToken(String);

impl TryFrom<String> for CacheToken {
    type Error = &'static str;

    fn try_from(token: String) -> std::result::Result<Self, Self::Error> {
        if token.len() != 32
            || !token
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        {
            return Err("试跑缓存标识无效");
        }
        Ok(Self(token))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ClearCache {
    token: CacheToken,
}

async fn clear_trial_cache(
    State(app): State<App>,
    Input(body): Input<ClearCache>,
) -> Result<StatusCode> {
    app.python
        .call("clear_trial_cache", json!({"token":body.token.0}))
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

// 浏览器只传随机标识。临时目录由主进程持有，模拟账户与各真实账户隔离。
async fn trial_cache_prefix(
    app: &App,
    token: Option<&CacheToken>,
    account: Option<i64>,
) -> Result<Option<String>> {
    let Some(token) = token else { return Ok(None) };
    let account = account.map_or_else(|| "sample".to_owned(), |id| id.to_string());
    let prefix = app
        .python
        .call(
            "trial_cache_prefix",
            json!({"token":token.0,"account":account}),
        )
        .await?;
    Ok(Some(serde_json::from_value(prefix)?))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Trial {
    account_id: Option<i64>,
    trial_cache: Option<CacheToken>,
    custom_calc_py_code: String,
    leverage_overrides: Option<Value>,
    simulation_broker: Option<String>,
    simulation_account: Option<Value>,
}

async fn trial(State(app): State<App>, Input(body): Input<Value>) -> Result<Json<Value>> {
    let input: Trial = serde_json::from_value(body)?;
    if let Some(id) = input.account_id {
        return app
            .jobs
            .in_flight
            .clone()
            .spawn(live_trial(app, id, input))
            .await?;
    }
    super::select_request(0);
    let broker = input
        .simulation_broker
        .as_deref()
        .unwrap_or_default()
        .trim()
        .to_lowercase();
    if broker.is_empty() {
        return Err(Error::invalid("请选择真实账户或模拟交易接口"));
    }
    let sample = tokio::task::spawn_blocking(move || {
        let info = crate::broker_registry::profile_manifest(&broker)
            .map_err(|e| Error::invalid(*e.details))?;
        let descriptor = &info["descriptor"];
        let mut sample = input
            .simulation_account
            .unwrap_or_else(|| descriptor["simulation_account"].clone());
        if sample.is_null() {
            return Err(Error::invalid("该交易接口未提供模拟账户预设"));
        }
        validate_sample(&sample, descriptor)?;
        if let Some(overrides) = input.leverage_overrides {
            validate_overrides(&overrides, &descriptor["leverage"])?;
            for key in ["long_leverage", "short_leverage"] {
                if !overrides[key].is_null() {
                    sample[key] = overrides[key].clone();
                }
            }
        }
        Ok::<_, Error>(sample)
    })
    .await??;
    let prefix = trial_cache_prefix(&app, input.trial_cache.as_ref(), None).await?;
    let result = app
        .python
        .call(
            "portfolio_sample",
            json!({
                "code":input.custom_calc_py_code, "simulation_account":sample, "cache_prefix":prefix
            }),
        )
        .await?;
    Ok(trial_result(&result, Value::Null, prefix.is_some()))
}

fn sample_symbol(row: &Value) -> Result<&str> {
    row["symbol"]
        .as_str()
        .filter(|s| !s.is_empty() && s.trim() == *s)
        .ok_or_else(|| Error::invalid("模拟标的不能为空或包含首尾空白"))
}

fn validate_sample(sample: &Value, descriptor: &Value) -> Result<()> {
    let account = &sample["account"];
    let currency = descriptor["currency"].as_str().unwrap_or_default();
    if currency.trim().is_empty() || account["currency"].as_str().unwrap_or("CNY") != currency {
        return Err(Error::invalid(format!("模拟账户币种必须为 {currency}")));
    }
    for field in ["available_cash", "total_asset"] {
        if account[field].as_f64().is_none_or(|n| n < 0.) {
            return Err(Error::invalid("模拟账户资金必须为非负数"));
        }
    }
    for key in ["long_leverage", "short_leverage"] {
        let n = sample[key]
            .as_f64()
            .ok_or_else(|| Error::invalid(format!("模拟账户需要数值 {key}")))?;
        validate_leverage(key, n, &descriptor["leverage"])?;
    }
    let mut symbols = HashSet::new();
    for quote in sample["quotes"]
        .as_array()
        .ok_or_else(|| Error::invalid("模拟行情必须为数组"))?
    {
        let symbol = sample_symbol(quote)?;
        if !symbols.insert(symbol) {
            return Err(Error::invalid(format!("重复模拟行情: {symbol}")));
        }
        validate_sample_quote(
            quote,
            symbol,
            descriptor["units"]["quantity_kind"] == "contract",
        )?;
    }
    validate_sample_positions(&account["positions"], &symbols)
}

fn validate_sample_positions(rows: &Value, symbols: &HashSet<&str>) -> Result<()> {
    if rows.is_null() {
        return Ok(());
    }
    let mut positions = HashSet::new();
    for row in rows
        .as_array()
        .ok_or_else(|| Error::invalid("模拟持仓必须为数组"))?
    {
        let symbol = sample_symbol(row)?;
        if !symbols.contains(symbol) {
            return Err(Error::invalid(format!("缺少模拟行情: {symbol}")));
        }
        let direction = row["direction"]
            .as_str()
            .ok_or_else(|| Error::invalid("模拟持仓方向无效"))?;
        if !positions.insert((symbol, direction)) {
            return Err(Error::invalid(format!(
                "重复模拟持仓: {symbol} {direction}"
            )));
        }
        let volume = row["volume"]
            .as_f64()
            .ok_or_else(|| Error::invalid("模拟持仓数量必须为数值"))?;
        if !row["available_volume"]
            .as_f64()
            .is_some_and(|n| (0.0..=volume).contains(&n))
        {
            return Err(Error::invalid(format!(
                "模拟持仓数量需非负，可用量不能超过持仓量: {symbol}"
            )));
        }
        if !row["avg_price"].is_null() && row["avg_price"].as_f64().is_none_or(|n| n < 0.) {
            return Err(Error::invalid(format!(
                "模拟持仓成本价不能为负数: {symbol}"
            )));
        }
    }
    Ok(())
}

fn validate_sample_quote(quote: &Value, symbol: &str, contract: bool) -> Result<()> {
    if quote["last_price"].as_f64().is_none_or(|n| n <= 0.)
        || quote["volume"].as_f64().is_none_or(|n| n < 0.)
        || quote
            .get("turnover")
            .is_some_and(|v| v.as_f64().is_none_or(|n| n < 0.))
        || quote["timestamp"].as_i64().is_none_or(|n| n < 0)
    {
        return Err(Error::invalid(format!(
            "模拟行情价格需为正数，成交量、成交额和时间戳不能为负数: {symbol}"
        )));
    }
    for side in ["bids", "asks"] {
        for level in quote[side]
            .as_array()
            .ok_or_else(|| Error::invalid("模拟盘口必须为数组"))?
        {
            if !level.as_array().is_some_and(|pair| pair.len() == 2)
                || level[0].as_f64().is_none_or(|p| p <= 0.)
                || level[1].as_f64().is_none_or(|n| n < 0.)
            {
                return Err(Error::invalid(format!(
                    "模拟盘口价格需为正数、数量不能为负数: {symbol}"
                )));
            }
        }
    }
    if contract {
        for key in ["volume_multiple", "price_tick"] {
            if quote[key].as_f64().is_none_or(|n| n <= 0.) {
                return Err(Error::invalid(format!(
                    "模拟期货行情 {symbol} 需要正数 {key}"
                )));
            }
        }
    }
    Ok(())
}

fn validate_leverage(name: &str, value: f64, limits: &Value) -> Result<()> {
    let min = limits["min"]
        .as_f64()
        .ok_or_else(|| Error::invalid("缺少杠杆下限"))?;
    let max = limits["max"]
        .as_f64()
        .ok_or_else(|| Error::invalid("缺少杠杆上限"))?;
    let step = limits["step"]
        .as_f64()
        .filter(|n| *n > 0.)
        .ok_or_else(|| Error::invalid("无效杠杆步进"))?;
    let steps = (value - min) / step;
    if !(min..=max).contains(&value) || (steps - steps.round()).abs() > 1e-9 {
        return Err(Error::invalid(format!(
            "{name} 需在 {min}..{max} 之间，步进 {step}"
        )));
    }
    Ok(())
}

fn value_type(value: &Value) -> &'static str {
    match value {
        Value::Bool(_) => "bool",
        Value::String(_) => "str",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
        Value::Number(n) if n.is_f64() => "float",
        Value::Number(_) => "int",
        Value::Null => "null",
    }
}

fn validate_overrides(values: &Value, limits: &Value) -> Result<()> {
    const FIELDS: [&str; 2] = ["long_leverage", "short_leverage"];
    let invalid = |loc: Value, kind: &str, msg: String| {
        Error::invalid(json!([{
            "type":kind, "loc":loc, "msg":msg, "input":null
        }]))
    };
    let fields = values.as_object().ok_or_else(|| {
        invalid(
            json!(["body"]),
            "value_error",
            format!("Expected `object`, got `{}`", value_type(values)),
        )
    })?;
    let unknown: Vec<_> = fields
        .keys()
        .map(String::as_str)
        .filter(|k| !FIELDS.contains(k))
        .collect();
    if !unknown.is_empty() {
        return Err(invalid(
            json!(["body"]),
            "extra_forbidden",
            format!("extra_forbidden: 不支持的字段: {}", unknown.join(", ")),
        ));
    }
    for name in FIELDS {
        let raw = &values[name];
        if raw.is_null() {
            continue;
        }
        let error = |msg: String| {
            invalid(
                json!(["body", name]),
                "value_error",
                format!("{msg} - at `$.{name}`"),
            )
        };
        let value = raw.as_f64().ok_or_else(|| {
            error(format!(
                "Expected `float | null`, got `{}`",
                value_type(raw)
            ))
        })?;
        if value < 0. {
            return Err(error("Expected `float` >= 0.0".into()));
        }
        validate_leverage(name, value, limits)?;
    }
    Ok(())
}

// 客户端断开时，账户进程仍在试跑，等 RPC 结束再释放刷新锁。
async fn live_trial(app: App, id: i64, input: Trial) -> Result<Json<Value>> {
    if input.simulation_broker.is_some() || input.simulation_account.is_some() {
        return Err(Error::invalid("真实账户与模拟账户不能同时指定"));
    }
    let account = app
        .operation(
            portfolio_operation,
            json!({"op":"validation_context","account_id":id}),
        )
        .await?;
    super::select_request(id);
    let overrides = input.leverage_overrides.unwrap_or_default();
    if !overrides.is_null() {
        let broker = account["broker_type"]
            .as_str()
            .unwrap()
            .trim()
            .to_lowercase();
        let descriptor = app.plugins().await?["brokers"]
            .get(&broker)
            .ok_or_else(|| Error::invalid(format!("'未注册交易接口: {broker}'")))?;
        validate_overrides(&overrides, &descriptor["leverage"])?;
    }
    let _guard = app
        .try_refresh(Some(id), None)
        .await?
        .ok_or_else(|| Error::new(409, "账户正在执行或刷新，请稍后再试"))?;
    let request = PortfolioRequest {
        trial: true,
        capture_output: true,
        trial_cache_prefix: trial_cache_prefix(&app, input.trial_cache.as_ref(), Some(id)).await?,
        draft_source: Some(input.custom_calc_py_code),
        long_leverage: overrides["long_leverage"].as_f64(),
        short_leverage: overrides["short_leverage"].as_f64(),
        ..Default::default()
    };
    let owner = app.manager()?;
    let trial = async {
        let process = owner.resolve(id, true).await?;
        process
            .call::<RebalancePlan>("PlanRebalance", request, LIMIT)
            .await
    }
    .await;
    let plan = match trial {
        Ok(plan) => plan,
        Err(error) => {
            return Ok(trial_result(
                &json!({"error":rpc_error(error),"output":{}}),
                Value::Null,
                input.trial_cache.is_some(),
            ))
        }
    };
    let mut rows = preview_rows(&plan)?;
    if let Some(controls) = plan.symbol_controls {
        rows["symbol_controls"] = json!({
            "forbidden_symbols": controls.forbidden_symbols,
            "risk_symbols": controls.risk_symbols,
        });
    }
    let portfolio = plan
        .portfolio
        .ok_or_else(|| Error::internal("账户未返回试跑结果"))?;
    let result = json!({"targets":portfolio.targets,"mode":portfolio.mode,"output":portfolio.output,
        "error":script_error(&portfolio)?});
    Ok(trial_result(&result, rows, input.trial_cache.is_some()))
}

fn trial_result(result: &Value, preview: Value, cache_enabled: bool) -> Json<Value> {
    let error = &result["error"];
    // @trace $试跑结果
    trace!(
        passed = error.is_null(),
        line = error["error_line"].as_u64(),
        offset = error["error_offset"].as_u64()
    );
    let business = !error["error_code"].is_null() || !error["error_scope"].is_null();
    let mut data = json!({
        "valid":error.is_null(), "target":result["targets"],
        "target_mode":if error.is_null() { result["mode"].as_str().unwrap_or("weight") } else { "weight" },
        "error":error["message"],
        "business_error":business,
        "error_line":(!business).then_some(&error["error_line"]),
        "error_offset":(!business).then_some(&error["error_offset"]),
        "error_type":(!business).then_some(&error["error_type"]),
        "output":result["output"],
    });
    if let Some(output) = data["output"].as_object_mut().filter(|_| cache_enabled) {
        let hit = output.remove("cache_hit");
        let saved = output.remove("cache_saved");
        data["http_cache"] = json!({"hit":hit, "saved":saved});
    }
    if error.is_null() {
        data["preview"] = preview;
    } else {
        data["target"] = Value::Null;
    }
    Json(data)
}
