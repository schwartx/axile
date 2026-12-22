//! 手工流水及 CTP 结算单。柜台归档与确认采用分开，写入仍由存储事务核对版本。
mod income;

use crate::supervisor::server::params::Input;
use std::{collections::HashSet, time::Duration};

use axile_accounting::calendar;
use axile_storage::account as db;
use axum::{
    extract::{Path, State},
    http::{header, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, patch, post},
    Json, Router,
};
use chrono::{DateTime, FixedOffset, NaiveDate};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use tonic::Code;

use super::{now, App, Error, Params, Result};
use crate::{
    pb::{Settlement, StatementDate},
    runtime::clock::local,
    supervisor::now_us,
};
pub(super) use income::{income_operation, preview_income};

const QUERY_TIMEOUT: Option<Duration> = Some(Duration::from_secs(30));

pub(super) fn routes() -> Router<App> {
    Router::new()
        .route(
            "/account/{account_id}/cash-flows",
            get(list_flows).post(create_flow),
        )
        .route(
            "/account/{account_id}/cash-flows/{flow_id}",
            patch(edit_flow),
        )
        .route(
            "/account/{account_id}/cash-flows/{flow_id}/{action}",
            post(resolve_flow),
        )
        .route("/account/ctp/previous-trading-day", get(previous_day))
        .route("/account/{account_id}/settlement-days", get(statement_days))
        .route(
            "/account/{account_id}/settlement-flow",
            get(review_flow).post(apply_flows),
        )
        .route(
            "/account/{account_id}/settlement-statement",
            get(statement).delete(remove_statement),
        )
}

async fn cash_flow(app: &App, id: i64, op: &str, mut fields: Value) -> Result<Value> {
    if id <= 0 {
        return Err(Error::invalid("账户编号必须为正整数"));
    }
    fields["op"] = json!(op);
    fields["account_id"] = json!(id);
    fields["now"] = json!(now());
    app.db(move |path| Ok(db::cash_flows(path, &fields)))
        .await?
        .map_err(|e| {
            let status = match e.code.as_str() {
                "ACCOUNT_NOT_FOUND" | "CASH_FLOW_NOT_FOUND" => 404,
                "ACCOUNT_CONFLICT" | "CASH_FLOW_CHANGED" => 409,
                "INVALID_REQUEST" => 422,
                _ => 503,
            };
            Error::new(status, json!({"code":e.code,"message":e.error}))
        })
}

async fn list_flows(State(app): State<App>, Path(id): Path<i64>, q: Params) -> Result<Json<Value>> {
    let limit = q.int("limit", 100, 1, 500)?;
    let offset = q.int("offset", 0, 0, i64::MAX)?;
    if id <= 0 {
        return Err(Error::invalid("账户编号必须为正整数"));
    }
    let account = app.account(id).await?;
    let broker = account["broker_type"].as_str().unwrap();
    let descriptor = &app.plugins().await?["cash_flow_brokers"][broker];
    let mut result = cash_flow(&app, id, "list", json!({"limit":limit, "offset":offset})).await?;
    result["sync_supported"] = descriptor["sync_supported"].clone();
    result["currency"] = if broker == "rebalance_signal" {
        let snapshot = app
            .operation(db::asset_snapshot_latest, json!({"account_id":id}))
            .await?;
        json!(snapshot["assets"]["currency"]
            .as_str()
            .filter(|c| !c.is_empty())
            .or_else(|| account["account_config"]["manual_assets"]["currency"].as_str())
            .unwrap_or_default())
    } else {
        descriptor["currency"].clone()
    };
    Ok(Json(result))
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Flow {
    direction: String,
    amount: f64,
    occurred_at: DateTime<FixedOffset>,
    #[serde(default)]
    note: String,
}

async fn create_flow(
    State(app): State<App>,
    Path(id): Path<i64>,
    Input(flow): Input<Flow>,
) -> Result<(StatusCode, Json<Value>)> {
    let row = cash_flow(&app, id, "create", json!(flow)).await?;
    Ok((StatusCode::CREATED, Json(row)))
}

async fn edit_flow(
    State(app): State<App>,
    Path((id, flow_id)): Path<(i64, i64)>,
    Input(mut body): Input<Map<String, Value>>,
) -> Result<Json<Value>> {
    let revision = body.remove("revision").and_then(|v| v.as_i64());
    if flow_id <= 0 || !matches!(revision, Some(1..)) {
        return Err(Error::invalid("流水编号和版本必须为正整数"));
    }
    let mut fields = json!(serde_json::from_value::<Flow>(Value::Object(body))?);
    fields["id"] = json!(flow_id);
    fields["revision"] = json!(revision);
    cash_flow(&app, id, "edit", fields).await.map(Json)
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Resolution {
    revision: i64,
    manual_id: Option<i64>,
    manual_revision: Option<i64>,
}

async fn resolve_flow(
    State(app): State<App>,
    Path((id, flow_id, action)): Path<(i64, i64, String)>,
    Input(body): Input<Resolution>,
) -> Result<Json<Value>> {
    if !matches!(action.as_str(), "void" | "confirm" | "link") {
        return Err(Error::new(404, "操作不存在"));
    }
    if flow_id <= 0
        || body.revision <= 0
        || body.manual_id.is_some_and(|id| id <= 0)
        || body.manual_revision.is_some_and(|n| n <= 0)
    {
        return Err(Error::invalid("流水编号和版本必须为正整数"));
    }
    let mut fields = json!(body);
    fields["id"] = json!(flow_id);
    cash_flow(&app, id, &action, fields).await.map(Json)
}

fn uncached(data: Value) -> Response {
    ([(header::CACHE_CONTROL, "no-store")], Json(data)).into_response()
}

fn date(value: &str) -> Result<NaiveDate> {
    value.parse().map_err(|_| Error::invalid("日期无效"))
}

async fn previous_day(q: Params) -> Result<Json<Option<NaiveDate>>> {
    Ok(Json(calendar::previous_trading_day(date(
        q.required("before")?,
    )?)))
}

fn current(account: &Value) -> Result<()> {
    if !account["archived_at"].is_null() {
        return Err(Error::new(409, "账户已归档，请先恢复"));
    }
    Ok(())
}

async fn ctp_account(app: &App, id: i64) -> Result<Value> {
    let account = app.account(id).await?;
    current(&account)?;
    if account["broker_type"] != "ctp" {
        return Err(Error::invalid("结算单查询仅支持 CTP 账户"));
    }
    Ok(account)
}

async fn archive(app: &App, account: &Value, op: &str, mut fields: Value) -> Result<Value> {
    fields["account_id"] = account["id"].clone();
    fields["config_key"] = json!(db::config_key(
        account["broker_type"].as_str().unwrap(),
        &account["account_config"]
    )?);
    fields["op"] = json!(op);
    fields["now"] = json!(now());
    app.db(move |path| Ok(db::statements(path, &fields)))
        .await?
        .map_err(|e| {
            let status = match e.code.as_str() {
                "INVALID_REQUEST" => 422,
                "ACCOUNT_CONFLICT" => 409,
                _ => 503,
            };
            Error::new(status, e.error)
        })
}

pub(super) async fn local_statement_days(
    app: &App,
    account: &Value,
) -> Result<(Vec<String>, HashSet<String>)> {
    let config = &account["account_config"];
    if ["broker_id", "investor_id"]
        .iter()
        .any(|&k| config[k].as_str().is_none_or(str::is_empty))
    {
        return Ok(Default::default());
    }
    let result = archive(app, account, "days", json!({})).await?;
    let days = |key: &str| -> Result<Vec<String>> {
        result[key]
            .as_array()
            .unwrap()
            .iter()
            .map(|day| {
                NaiveDate::parse_from_str(day.as_str().unwrap(), "%Y%m%d")
                    .map(|d| d.to_string())
                    .map_err(Error::internal)
            })
            .collect()
    };
    Ok((days("days")?, days("empty")?.into_iter().collect()))
}

async fn statement_days(
    State(app): State<App>,
    Path(id): Path<i64>,
    q: Params,
) -> Result<Response> {
    let start = q.get("start").map(date).transpose()?;
    let end = q.get("end").map(date).transpose()?;
    let account = ctp_account(&app, id).await?;
    let (local, mut saved) = local_statement_days(&app, &account).await?;
    let mut missing = vec![];
    if let (Some(start), Some(end)) = (start, end) {
        let span = (end - start).num_days();
        if !(0..=3660).contains(&span) {
            return Err(Error::invalid("请选择不超过十年的有效日期区间"));
        }
        saved.extend(local.iter().cloned());
        for i in 0..=span {
            let day = end - chrono::Duration::days(i);
            if saved.contains(&day.to_string()) {
                continue;
            }
            match calendar::is_trading_day(day) {
                Some(true) => missing.push(day),
                Some(false) => (),
                None => {
                    return Err(Error::invalid(format!(
                        "{day} 缺少交易日历，请缩小日期范围"
                    )))
                }
            }
        }
    }
    Ok(uncached(json!({"local":local,"missing":missing})))
}

async fn review_flow(State(app): State<App>, Path(id): Path<i64>, q: Params) -> Result<Response> {
    let day = date(q.required("trading_day")?)?
        .format("%Y%m%d")
        .to_string();
    let account = ctp_account(&app, id).await?;
    archive(&app, &account, "review", json!({"day":day}))
        .await
        .map(uncached)
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Selection {
    day: String,
    downloaded_at_us: i64,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Batch {
    items: Vec<Input<Selection>>,
}

async fn apply_flows(
    State(app): State<App>,
    Path(id): Path<i64>,
    Input(batch): Input<Batch>,
) -> Result<Json<Value>> {
    let account = ctp_account(&app, id).await?;
    archive(&app, &account, "apply", json!(batch))
        .await
        .map(Json)
}

async fn remove_statement(
    State(app): State<App>,
    Path(id): Path<i64>,
    q: Params,
) -> Result<Json<Value>> {
    let day = date(q.required("trading_day")?)?
        .format("%Y%m%d")
        .to_string();
    let version: i64 = q
        .required("downloaded_at_us")?
        .parse()
        .map_err(|_| Error::invalid("无效结算单版本"))?;
    let account = ctp_account(&app, id).await?;
    archive(
        &app,
        &account,
        "remove",
        json!({"day":day,"downloaded_at_us":version}),
    )
    .await
    .map(Json)
}

async fn statement(State(app): State<App>, Path(id): Path<i64>, q: Params) -> Result<Response> {
    let day = q.get("trading_day").map(date).transpose()?;
    query_settlement_statement(&app, id, day, q.boolean("refresh", false)?)
        .await
        .map(uncached)
}

pub(super) async fn query_settlement_statement(
    app: &App,
    id: i64,
    day: Option<NaiveDate>,
    refresh: bool,
) -> Result<Value> {
    let account = ctp_account(app, id).await?;
    let compact = day
        .map(|d| d.format("%Y%m%d").to_string())
        .unwrap_or_default();
    if day.is_some() && !refresh {
        let cached = archive(app, &account, "read", json!({"day":compact})).await?;
        if cached["documents"]
            .as_array()
            .is_some_and(|docs| !docs.is_empty())
        {
            return Ok(cached);
        }
    }
    let today = local(now_us()).date_naive();
    let open = day
        .filter(|d| *d < today)
        .and_then(calendar::is_trading_day);
    if open == Some(false) && !refresh {
        return Ok(json!({"documents":[]}));
    }
    let key = db::config_key("ctp", &account["account_config"])?;
    let result = fetch_statement(app.clone(), id, key, compact.clone()).await?;
    if open == Some(true) && result["documents"].as_array().is_some_and(Vec::is_empty) {
        archive(app, &account, "empty", json!({"day":compact})).await?;
    }
    Ok(result)
}

async fn fetch_statement(app: App, id: i64, key: String, day: String) -> Result<Value> {
    // 浏览器断开时，刷新占位仍须保持到柜台查询结束。
    app.jobs
        .in_flight
        .clone()
        .spawn(async move {
            let _guard = app
                .try_refresh(Some(id), None)
                .await?
                .ok_or_else(|| Error::new(409, "账户正在执行或查询，请稍后重试"))?;
            let owner = app.manager()?;
            let reply: Settlement = async {
                owner
                    .existing((id, key))?
                    .call("GetSettlementInfo", StatementDate { day }, QUERY_TIMEOUT)
                    .await
            }
            .await
            .map_err(|status| {
                if status.code() == Code::DeadlineExceeded {
                    Error::new(504, "结算单查询超时，请稍后重试")
                } else {
                    Error::disconnected(&status)
                        .unwrap_or_else(|| Error::rpc(&status, "结算单查询失败"))
                }
            })?;
            serde_json::from_slice(&reply.statement_json).map_err(Error::internal)
        })
        .await?
}
