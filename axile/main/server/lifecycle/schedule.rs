//! 预览和账户进程共用交易日历、Cron 与补发规则。
use crate::supervisor::server::params::Input;
use std::collections::{BTreeMap, BTreeSet};

use axile_accounting::{calendar, market::CalendarStatus};
use axum::{
    extract::{Path, State},
    Json,
};
use serde::Deserialize;
use serde_json::{json, Map, Value};

use super::{db, App, Error, Result};
use crate::runtime::{
    clock::{iso, local, Local},
    schedule::preview::{validate_phase, SchedulePreview},
};
use crate::supervisor::now_us;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Phase {
    #[serde(default)]
    enabled: bool,
    time: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Supplement {
    count: u8,
    interval_minutes: u8,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PreviewRequest {
    market: String,
    cron_expr: String,
    #[serde(default)]
    broker_options: BTreeMap<String, Map<String, Value>>,
    supplement: Option<Input<Supplement>>,
    scheduled_ats: Option<Vec<String>>,
    after: Option<String>,
    #[serde(default = "default_limit")]
    limit: usize,
}

fn default_limit() -> usize {
    5
}

fn field_error(field: &str, message: impl Into<String>) -> Error {
    Error::invalid(
        json!([{"type":"value_error","loc":["body",field],"msg":message.into(),"input":null}]),
    )
}

fn prepare(
    markets: &Value,
    market: &str,
    config: &Value,
    supplement: Option<Supplement>,
) -> Result<SchedulePreview> {
    let schedule = markets[market]
        .as_str()
        .ok_or_else(|| field_error("market", format!("未注册市场 '{market}'")))?
        .parse()
        .map_err(Error::internal)?;
    if config["broker_options"].get("gm").is_some() && market != "cn_stock" {
        return Err(field_error(
            "market",
            "集合竞价和盘后定价交易配置仅适用于中国股票市场",
        ));
    }
    let steps = match supplement {
        Some(Supplement {
            count: count @ 1..=10,
            interval_minutes: minutes @ 1..=60,
        }) => Some((count, minutes)),
        Some(_) => {
            return Err(field_error(
                "supplement",
                "补发次数须为 1–10，间隔须为 1–60 分钟",
            ))
        }
        None => None,
    };
    SchedulePreview::new(schedule, config, steps).map_err(|e| field_error("cron_expr", e.message))
}

fn timestamp(value: &str, field: &str) -> Result<Local> {
    let at =
        Local::parse_from_rfc3339(value).map_err(|_| field_error(field, "时间必须包含时区"))?;
    Ok(local(at.timestamp_micros()))
}

pub(super) async fn preview(
    State(app): State<App>,
    Input(input): Input<PreviewRequest>,
) -> Result<Json<Value>> {
    if !(1..=100).contains(&input.limit) {
        return Err(field_error("limit", "预览条数须为 1–100"));
    }
    let after = input
        .after
        .as_deref()
        .map(|s| timestamp(s, "after"))
        .transpose()?;
    let selected = if let Some(times) = input.scheduled_ats {
        if !(1..=100).contains(&times.len()) {
            return Err(field_error("scheduled_ats", "请选择 1–100 个触发时间"));
        }
        let points = times
            .iter()
            .map(|s| timestamp(s, "scheduled_ats"))
            .collect::<Result<BTreeSet<_>>>()?;
        Some(points.into_iter().collect())
    } else {
        None
    };
    for (broker, phases) in &input.broker_options {
        if broker != "gm" {
            return Err(field_error(
                "broker_options",
                format!("交易接口 {broker} 不支持专属调度配置"),
            ));
        }
        for (name, value) in phases {
            let Input(phase): Input<Phase> = serde_json::from_value(value.clone())
                .map_err(|e| field_error("broker_options", e.to_string()))?;
            validate_phase(name, &phase.time, phase.enabled)
                .map_err(|e| field_error("broker_options", e))?;
        }
    }
    let config = json!({"cron_expr":input.cron_expr,"broker_options": input.broker_options});
    let plan = prepare(
        &app.plugins().await?["markets"],
        &input.market,
        &config,
        input.supplement.map(|Input(item)| item),
    )?;
    let now = local(now_us());
    let calendar = plan.calendar();
    let unavailable = plan.status(now) == CalendarStatus::Unavailable;
    let paged = selected.is_none();
    let mut items = plan.page(
        after.unwrap_or(now),
        after.is_some(),
        input.limit + 1,
        selected,
    );
    let has_more = paged && items.len() > input.limit;
    if has_more {
        items.pop();
    }
    for item in &mut items {
        let phase = item.as_object_mut().unwrap().remove("phase").unwrap();
        item["phase_label"] = match phase.as_str() {
            Some(name) => app.config["stock_special_windows"][name]["label"].clone(),
            None => Value::Null,
        };
    }
    let cursor = items
        .last()
        .filter(|_| paged)
        .map(|item| &item["scheduled_at"]);
    Ok(Json(json!({
        "timezone":"Asia/Shanghai",
        "evaluated_at":iso(now),
        "calendar":{
            "requirement":if calendar.is_some() {"required"} else {"not_required"},
            "availability":if unavailable {"unavailable"} else if calendar.is_some() {"available"} else {"not_required"},
            "unavailable_reason":unavailable.then_some("uncovered"),
            "calendar_id":calendar.map(|c|c.0),
            "label":calendar.map(|c|c.1),
            "coverage_start":calendar.map(|_| calendar::START.to_string()),
            "coverage_end":calendar.map(|_| calendar::END.to_string()),
        },
        "items":items, "next_cursor":cursor, "has_more":has_more,
    })))
}

pub(super) async fn next(State(app): State<App>, Path(id): Path<i64>) -> Result<Json<Value>> {
    let context = app
        .operation(db::account_next_run_context, json!({"account_id":id}))
        .await?;
    let account = &context["account"];
    let active = account["is_started"] == true
        && account["archived_at"].is_null()
        && !account["portfolio_id"].is_null()
        && account["cron_expr"]
            .as_str()
            .is_some_and(|expr| !expr.trim().is_empty());
    let (mut runs, mut executions) = (Vec::new(), Vec::new());
    if active {
        let supplement =
            serde_json::from_value(account["supplement"].clone()).map_err(Error::internal)?;
        let plan = prepare(
            &app.plugins().await?["markets"],
            account["market"].as_str().unwrap(),
            account,
            supplement,
        )?;
        let now = local(now_us());
        (runs, executions) = plan.next_times(now);
        if !account["supplement"].is_null() {
            for pending in context["pending_scheduled_at"].as_array().unwrap() {
                let at = Local::parse_from_rfc3339(pending.as_str().unwrap())
                    .map_err(Error::internal)?;
                if at > now {
                    executions.push(at);
                }
            }
            executions.sort();
            executions.dedup();
            executions.truncate(3);
        }
    }
    let runs: Vec<_> = runs.into_iter().map(iso).collect();
    Ok(Json(json!({
        "account_id":id, "is_scheduled":active,
        "next_run_time":runs.first(), "next_run_times":runs,
        "next_execution_times":executions.into_iter().map(iso).collect::<Vec<_>>(),
    })))
}
