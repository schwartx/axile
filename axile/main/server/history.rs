//! 只读历史数据从数据库快照直接返回，查阅历史不启动账户。
use axile_storage::{account::execution_read, assets, executions, history, journal, symbols};
use axum::{
    extract::{Path, State},
    response::Response,
    routing::get,
    Json, Router,
};
use rust_decimal::{prelude::ToPrimitive, Decimal, RoundingStrategy};
use serde_json::{json, Value};

use super::{raw_json, App, Error, Params, Result};

pub(super) fn routes() -> Router<App> {
    Router::new()
        .route("/account/{account_id}/asset_snapshots", get(snapshots))
        .route("/account/{account_id}/changes", get(changes))
        .route("/account/{account_id}/activity", get(activity))
        .route(
            "/account/{account_id}/activity/symbols",
            get(activity_symbols),
        )
        .route("/account/execute_records/{account_id}", get(records))
        .route(
            "/account/execute_records/{account_id}/{record_id}",
            get(record),
        )
        .route("/account/executions/{execution_id}", get(status))
        .route("/account/executions/{execution_id}/detail", get(detail))
        .route("/account/executions/{execution_id}/events", get(events))
        .route(
            "/account/executions/{execution_id}/artifacts",
            get(artifacts),
        )
        .route("/account/executions/{execution_id}/trace", get(trace))
        .route(
            "/account/executions/{execution_id}/control/events",
            get(control_events),
        )
        .route(
            "/account/{account_id}/control/audit/summary",
            get(control_summary),
        )
        .route(
            "/account/{account_id}/control/audit/executions",
            get(control_executions),
        )
        .route("/account/{account_id}/signal-config", get(signal_config))
        .route("/account/{account_id}/signal/records", get(signals))
}

async fn snapshots(State(app): State<App>, Path(id): Path<i64>, q: Params) -> Result<Response> {
    let (skip, limit) = q.page()?;
    app.db(move |path| history::snapshot(path, |c| assets::page(c, id, skip, limit)))
        .await
        .map(raw_json)
}

async fn changes(State(app): State<App>, Path(id): Path<i64>, q: Params) -> Result<Response> {
    let (skip, limit) = q.page()?;
    let request = json!({
        "account_id":id, "skip":skip, "limit":limit, "field":q.get("field").unwrap_or_default(),
        "start":q.get("start"), "end":q.get("end"),
    });
    app.operation(history::changes, request).await.map(raw_json)
}

async fn activity(State(app): State<App>, Path(id): Path<i64>, q: Params) -> Result<Response> {
    let (skip, limit) = q.page()?;
    app.db(move |path| {
        history::snapshot(path, |c| {
            journal::page(c, id, skip, limit, q.get("since"), q.get("until"))
        })
    })
    .await
    .map(raw_json)
}

async fn activity_symbols(
    State(app): State<App>,
    Path(id): Path<i64>,
    q: Params,
) -> Result<Response> {
    let since = q.required("since")?.to_owned();
    let until = q.required("until")?.to_owned();
    app.db(move |path| {
        history::snapshot(path, |c| {
            symbols::query(
                c,
                id,
                &since,
                &until,
                q.get("symbol").filter(|s| !s.is_empty()),
            )
        })
    })
    .await
    .map(raw_json)
}

async fn records(State(app): State<App>, Path(id): Path<i64>, q: Params) -> Result<Response> {
    let (skip, limit) = q.page()?;
    let record = q.optional_int("record_id", i64::MIN, i64::MAX)?;
    app.db(move |path| {
        history::snapshot(path, |c| {
            executions::page(c, id, skip, limit, q.get("execution_id"), record)
        })
    })
    .await
    .map(raw_json)
}

async fn record(State(app): State<App>, Path((id, record)): Path<(i64, i64)>) -> Result<Response> {
    app.db(move |path| history::snapshot(path, |c| executions::detail(c, id, record)))
        .await
        .map(raw_json)
}

pub(super) async fn execution_status(app: &App, execution_id: &str) -> Result<Value> {
    let payload = app
        .operation(
            execution_read,
            json!({"op":"status", "execution_id":execution_id}),
        )
        .await?;
    if payload.is_null() {
        return Err(Error::new(404, "执行不存在"));
    }
    Ok(payload)
}

async fn status(State(app): State<App>, Path(execution): Path<String>) -> Result<Json<Value>> {
    let mut payload = execution_status(&app, &execution).await?;
    // 只有受理凭据时还没有执行结果字段。
    if let Some(fields) = payload.as_object_mut() {
        fields.entry("outcome").or_insert(Value::Null);
        fields.entry("outcome_reason").or_insert(Value::Null);
        fields.entry("outcome_symbols").or_insert(json!([]));
        fields.insert("progress".into(), Value::Null);
    }
    Ok(Json(payload))
}

async fn detail(
    State(app): State<App>,
    Path(execution): Path<String>,
    q: Params,
) -> Result<Json<Value>> {
    let id = q
        .optional_int("account_id", i64::MIN, i64::MAX)?
        .ok_or_else(|| Error::invalid("缺少 account_id"))?;
    let request = json!({"op":"detail", "execution_id":execution, "account_id":id});
    let mut record = app.operation(execution_read, request).await?;
    Ok(Json(record["view"].take()))
}

async fn events(
    State(app): State<App>,
    Path(execution): Path<String>,
    q: Params,
) -> Result<Json<Value>> {
    let (skip, limit) = q.page()?;
    let request = json!({"execution_id":execution, "skip":skip, "limit":limit});
    app.operation(history::list_execution_events_json, request)
        .await
        .map(Json)
}

async fn artifacts(
    State(app): State<App>,
    Path(execution): Path<String>,
    q: Params,
) -> Result<Json<Value>> {
    let (skip, limit) = q.page()?;
    let request = json!({"execution_id":execution, "skip":skip, "limit":limit});
    app.operation(history::list_execution_artifacts_json, request)
        .await
        .map(Json)
}

async fn control_events(
    State(app): State<App>,
    Path(execution): Path<String>,
    q: Params,
) -> Result<Json<Value>> {
    let request = json!({
        "execution_id":execution, "skip":q.int("skip", 0, 0, i64::MAX)?, "limit":q.int("limit", 200, 1, 500)?,
        "symbol":q.get("symbol"), "operation":q.get("operation"),
    });
    app.operation(history::control_audit_events, request)
        .await
        .map(Json)
}

async fn control_summary(
    State(app): State<App>,
    Path(id): Path<i64>,
    q: Params,
) -> Result<Json<Value>> {
    let request = json!({"account_id":id, "control_date":q.required("control_date")?});
    app.operation(history::control_audit_summary, request)
        .await
        .map(Json)
}

async fn control_executions(
    State(app): State<App>,
    Path(id): Path<i64>,
    q: Params,
) -> Result<Json<Value>> {
    let (skip, limit) = q.page()?;
    let request = json!({"account_id":id, "control_date":q.required("control_date")?, "skip":skip, "limit":limit});
    app.operation(history::control_audit_executions, request)
        .await
        .map(Json)
}

async fn signal_account(app: &App, id: i64) -> Result<Value> {
    let mut account = app.account(id).await?;
    if account["broker_type"] != "rebalance_signal" {
        return Err(Error::new(404, "该账户不是调仓信号账户"));
    }
    Ok(account["account_config"].take())
}

async fn signal_config(State(app): State<App>, Path(id): Path<i64>) -> Result<Response> {
    let config = signal_account(&app, id).await?;
    app.python
        .bytes("account_signal.signal_config", json!({"config":config}))
        .await
        .map(raw_json)
}

fn amount(value: &Value) -> Result<Decimal> {
    value.to_string().parse().map_err(Error::internal)
}

fn order_amounts(record: &mut Value) -> Result<()> {
    let adjustment = &record["adjustment"];
    if adjustment["kind"] != "order" || adjustment["status"] != "compared" {
        return Ok(());
    }
    let mut amounts = json!({});
    let changes = adjustment["changes"]
        .as_object()
        .ok_or_else(|| Error::internal("调仓信号缺少变动明细"))?;
    for (symbol, change) in changes {
        let Some(price) = record["settlement_prices"].get(symbol) else {
            continue;
        };
        let delta = amount(&change["delta"])?;
        if !delta.is_zero() {
            // 与通知中的 Decimal ROUND_HALF_UP 保持同一分位舍入。
            let value = delta
                .abs()
                .checked_mul(amount(price)?)
                .ok_or_else(|| Error::internal("调仓金额超出范围"))?;
            amounts[symbol] = json!(value
                .round_dp_with_strategy(2, RoundingStrategy::MidpointAwayFromZero)
                .to_f64());
        }
    }
    record["order_amounts"] = amounts;
    Ok(())
}

async fn signals(State(app): State<App>, Path(id): Path<i64>, q: Params) -> Result<Json<Value>> {
    let symbol = q.get("symbol");
    if symbol.is_some_and(|s| s.chars().count() > 80)
        || !matches!(q.get("status"), None | Some("SUCCEEDED" | "FAILED"))
        || !matches!(q.get("trigger_source"), None | Some("manual" | "scheduler"))
    {
        return Err(Error::invalid("无效的调仓信号筛选条件"));
    }
    let since = q
        .optional_int("days", 1, 365)?
        .map(|days| axile_storage::utc_observation(super::super::now_us() - days * 86_400_000_000))
        .transpose()
        .map_err(Error::internal)?;
    let request = json!({
        "account_id":id, "limit":q.int("limit",30,1,100)?, "before":q.optional_int("before",1,i64::MAX)?,
        "since":since, "status":q.get("status"), "trigger_source":q.get("trigger_source"),
        "symbol":symbol.map(str::trim).filter(|s| !s.is_empty()), "include_daily_pnl":q.boolean("include_daily_pnl",true)?,
    });
    signal_account(&app, id).await?;
    let mut page = app.operation(history::signal_records, request).await?;
    if let Some(records) = page["items"].as_array_mut() {
        for record in records {
            order_amounts(record)?;
        }
    }
    Ok(Json(page))
}

async fn trace(
    State(app): State<App>,
    Path(execution): Path<String>,
    q: Params,
) -> Result<Json<Value>> {
    let (skip, limit) = q.page()?;
    let root = app.config["trace_root"]
        .as_str()
        .ok_or_else(|| Error::new(503, "系统尚未完成初始化"))?
        .to_owned();
    let result = tokio::task::spawn_blocking(move || {
        history::trace(
            &root,
            &execution,
            q.get("symbol"),
            q.get("order_id"),
            skip,
            limit,
        )
    })
    .await??;
    Ok(Json(result))
}
