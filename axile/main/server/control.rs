//! 账户流控编辑器、监控快照和报撤单告警阈值。预览不写入账户配置。
use crate::supervisor::server::params::Input;
use axile_storage::{
    account::{parse_override, resolve, EffectiveAccountControlPolicy},
    server::{ensure_compatible, save_call_limits, ConfigError},
};
use axum::{
    extract::{Path, State},
    response::Response,
    routing::{get, put},
    Json, Router,
};
use serde_json::{json, Value};

use super::{raw_json, App, Error, Params, Result};

pub(super) fn routes() -> Router<App> {
    Router::new()
        .route("/account/{account_id}/control/policy", get(policy))
        .route("/account/{account_id}/control/monitor", get(monitor))
        .route(
            "/account/{account_id}/control/call-limits",
            put(call_limits),
        )
}

async fn monitor(State(app): State<App>, Path(id): Path<i64>) -> Result<Response> {
    app.account(id).await?;
    let owner = app.manager()?;
    let data = owner
        .quota
        .refresh(owner, Some(id))
        .await?
        .ok_or_else(|| Error::new(404, "账户不存在"))?;
    Ok(raw_json(data))
}

async fn call_limits(
    State(app): State<App>,
    Path(id): Path<i64>,
    Input(payload): Input<Value>,
) -> Result<Json<Value>> {
    const FIELDS: [&str; 3] = ["order_limit", "cancel_limit", "combined_limit"];
    let Value::Object(mut limits) = payload else {
        return Err(Error::invalid(json!([{
            "type":"dict_type", "loc":["body"], "input":payload,
            "msg":"Input should be a valid dictionary"
        }])));
    };
    let unknown: Vec<_> = limits
        .keys()
        .map(String::as_str)
        .filter(|k| !FIELDS.contains(k))
        .collect();
    if !unknown.is_empty() {
        return Err(Error::invalid(json!([{
            "type":"extra_forbidden", "loc":["body"], "input":null,
            "msg":format!("extra_forbidden: 不支持的字段: {}", unknown.join(", "))
        }])));
    }
    for key in FIELDS {
        let value = limits.entry(key).or_insert(Value::Null);
        if !value.is_null() && !matches!(value.as_i64(), Some(1..=1_000_000_000)) {
            return Err(Error::invalid(json!([{
                "type":"value_error", "loc":["body", key], "input":null,
                "msg":"调用阈值必须是 1 到 1000000000 的整数或空值"
            }])));
        }
    }
    app.account(id).await?;
    Ok(Json(
        app.operation(save_call_limits, json!({"account_id":id, "limits":limits}))
            .await?,
    ))
}

const PRESETS: [(&str, &str, &str); 2] = [
    ("default", "默认", "适合通用交易接口"),
    ("ctp", "CTP", "适合 CTP 期货与期权交易"),
];

fn operation(policy: &EffectiveAccountControlPolicy, key: &str, index: usize) -> Value {
    let extra;
    let (name, description, category) = match key {
        "authenticate" => ("认证", "向 CTP 交易前置提交客户端认证", "连接操作"),
        "trader_login" => ("交易登录", "登录 CTP 交易前置", "连接操作"),
        "query_settlement_status" => ("查询结算确认", "查询当前交易日结算确认状态", "连接操作"),
        "confirm_settlement" => ("确认结算", "确认当前交易日结算信息", "连接操作"),
        "place_order" => ("下单", "提交新的交易委托", "常用操作"),
        "cancel_order" => ("撤单", "撤销尚未完成的交易委托", "常用操作"),
        "query_order" => ("查询订单", "查询单个或当前未完成订单", "常用操作"),
        "query_trades" => ("查询成交", "查询订单成交明细", "查询操作"),
        "query_instruments" => ("查询合约", "查询可交易合约信息", "查询操作"),
        "query_account" => ("查询资金", "查询账户资金信息", "查询操作"),
        "query_positions" => ("查询持仓", "查询账户持仓信息", "查询操作"),
        "query_depth_market_data" => ("查询行情", "向 CTP 柜台查询合约行情快照", "查询操作"),
        "query_orders" => ("查询委托", "查询 CTP 委托记录", "查询操作"),
        "ctp_query_trades" => ("查询 CTP 成交", "查询 CTP 柜台成交记录", "查询操作"),
        "query_settlement_info" => ("查询结算单", "查询账户结算信息", "查询操作"),
        "cancel_order_ctp" => ("CTP 撤单", "向 CTP 交易前置提交撤单", "交易操作"),
        "option_exercise" => ("期权行权", "提交期权行权请求", "期权操作"),
        "option_abandon" => ("期权放弃", "提交期权放弃请求", "期权操作"),
        "option_self_close" => ("期权自对冲", "提交期权自对冲请求", "期权操作"),
        "cancel_option_exercise" => ("撤销期权行权", "撤销尚未完成的期权行权请求", "期权操作"),
        "cancel_option_abandon" => ("撤销期权放弃", "撤销尚未完成的期权放弃请求", "期权操作"),
        "cancel_option_self_close" => {
            ("撤销期权自对冲", "撤销尚未完成的期权自对冲请求", "期权操作")
        }
        _ => {
            extra = format!("扩展操作 {index}");
            (extra.as_str(), "交易接口提供的扩展流控操作", "扩展操作")
        }
    };
    let groups: Vec<_> = policy
        .operation_groups
        .get(key)
        .into_iter()
        .flatten()
        .collect();
    json!({"key":key,"display_name":name,"description":description,"category":category,"groups":groups})
}

fn policy_fields(p: &EffectiveAccountControlPolicy) -> Value {
    json!({"timezone":p.timezone, "operations":p.operations, "groups":p.groups})
}

fn saved_error(error: ConfigError) -> Error {
    Error::new(500, json!(error))
}

async fn policy(State(app): State<App>, Path(id): Path<i64>, query: Params) -> Result<Json<Value>> {
    let account = app.account(id).await?;
    let broker = account["broker_type"]
        .as_str()
        .ok_or_else(|| Error::internal("账户缺少交易接口"))?;
    let requested = query.get("preset_key");
    let key = requested.filter(|s| !s.is_empty()).unwrap_or_else(|| {
        account["account_control_preset"]
            .as_str()
            .unwrap_or("default")
    });
    ensure_compatible(key, broker)
        .map_err(|error| Error::new(if requested.is_some() { 422 } else { 500 }, json!(error)))?;
    let preset = resolve(key.into(), None).map_err(saved_error)?;
    let overrides =
        parse_override(account["account_control_override"].clone()).map_err(saved_error)?;
    let merged = overrides
        .as_ref()
        .map(|o| resolve(key.into(), Some(o)))
        .transpose()
        .map_err(saved_error)?;
    let effective = merged.as_ref().unwrap_or(&preset);
    let presets: Vec<_> = PRESETS
        .iter()
        .filter(|(k, _, _)| ensure_compatible(k, broker).is_ok())
        .map(
            |(k, name, description)| json!({"key":k,"display_name":name,"description":description}),
        )
        .collect();
    let display_name = PRESETS
        .iter()
        .find(|(k, _, _)| *k == key)
        .map_or("扩展方案", |p| p.1);
    let operations: Vec<_> = effective
        .operations
        .keys()
        .enumerate()
        .map(|(i, k)| operation(effective, k, i + 1))
        .collect();
    let groups: Vec<_> = effective.groups.keys().enumerate().map(|(i, k)| {
        if k == "ctp_td_global" {
            json!({
                "key": k,
                "display_name": "CTP TraderApi 请求总间隔",
                "description": "认证、登录、结算、下单、撤单、期权及查询的真实 TraderApi 请求共同受此限制"
            })
        } else {
            json!({
                "key": k,
                "display_name": format!("扩展共享限制 {}", i + 1),
                "description": "交易接口提供的共享流控限制"
            })
        }
    }).collect();
    Ok(Json(json!({
        "preset_key":key, "preset_display_name":display_name, "compatible_presets":presets,
        "timezone_display_name":if effective.timezone == "Asia/Shanghai" { "中国标准时间（UTC+8）" } else { "账户配置时区" },
        "override":overrides, "preset_policy":policy_fields(&preset), "effective_policy":policy_fields(effective),
        "operations":operations, "groups":groups,
    })))
}
