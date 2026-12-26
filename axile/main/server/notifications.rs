//! SQLite 串行领取同一账户的通知。不同账户独立派发，未知结果不重放。
mod cards;
mod signal;

use std::{collections::HashMap, net::Ipv4Addr, time::Duration};

use axile_storage::server::{
    notification_claim, notification_context_data, notification_finish, notification_preview,
    notification_record_system, notification_recover, notification_scripts,
};
use axum::{
    extract::{Path, State},
    http::header,
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use futures_util::{stream::FuturesUnordered, StreamExt};
use serde::{Deserialize, Deserializer};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::{sync::mpsc::UnboundedReceiver, task::JoinHandle, time::timeout};

use super::{now, params::Input, App, Error, Result};
use crate::{
    pb::{Assets, Empty},
    runtime::clock::local,
    supervisor::now_us,
};

type Delivery = std::result::Result<(), String>;

pub(super) fn routes() -> Router<App> {
    Router::new()
        .route("/account/{account_id}/feishu/key", get(webhook))
        .route("/account/{account_id}/feishu/test", post(test_card))
        .route(
            "/account/{account_id}/notification/default",
            get(default_code),
        )
        .route("/account/{account_id}/notification/test", post(test_script))
}

pub(super) async fn start(app: &App, mut rx: UnboundedReceiver<i64>) -> Result<JoinHandle<()>> {
    // 同一笔恢复事务把遗留 calling 标为 unknown，并返回所有仍有 pending 的账户。
    let recovered = app
        .operation(notification_recover, json!({"finished_at":now()}))
        .await?;
    for _ in recovered["summary_errors"].as_array().unwrap() {
        // @trace 恢复通知摘要失败
        trace!();
    }
    for id in recovered["account_ids"].as_array().unwrap() {
        app.jobs.notify(id.as_i64().unwrap());
    }
    let app = app.clone();
    Ok(tokio::spawn(async move {
        // 在派发前准备旧配置，不在启动或交易路径等待 Python。
        match app.db(notification_scripts).await {
            Ok(scripts) => {
                for code in scripts {
                    if requirements(&app, &code, false).await.is_err() {
                        // @trace 准备通知声明失败
                        trace!();
                    }
                }
            }
            Err(_) => {
                // @trace 读取通知声明失败
                trace!()
            }
        }
        let mut running = HashMap::new();
        let mut tasks = FuturesUnordered::new();
        loop {
            tokio::select! {
                _ = app.stop.cancelled() => break,
                id = rx.recv() => {
                    let Some(id) = id else { break };
                    // 最后一笔空查询与任务退出之间也可能提交新事件。
                    if let Some(rerun) = running.get_mut(&id) {
                        *rerun = true;
                    } else {
                        running.insert(id, false);
                        tasks.push(dispatch(&app, id));
                    }
                }
                Some(id) = tasks.next(), if !tasks.is_empty() => {
                    if running.remove(&id) == Some(true) {
                        app.jobs.notify(id);
                    }
                }
            }
        }
        // 已领取的任务必须完成回执，未领取的仍由 SQLite 保存。
        while tasks.next().await.is_some() {}
    }))
}

async fn dispatch(app: &App, id: i64) -> i64 {
    while !app.stop.is_cancelled() {
        let op = crate::runtime::trace::Operation::start(id, "notification");
        match op.scope(send_next(app, id)).await {
            Ok(true) => (),
            Ok(false) => break,
            Err(_) => {
                op.run(|| {
                    // @trace 通知派发中断
                    trace!()
                });
                break;
            }
        }
    }
    id
}

async fn send_next(app: &App, id: i64) -> Result<bool> {
    let mut event = app
        .operation(notification_claim, json!({"account_id":id}))
        .await?;
    if event.is_null() {
        return Ok(false);
    }
    // @trace 已领取通知
    trace!(sequence = event["sequence"].as_i64());
    let result = match event["event_type"].as_str() {
        Some("account_control.warning" | "account_connection_failure" | "execution_timeout") => {
            Some(system(app, &event["context"]).await)
        }
        _ => account(app, &mut event).await,
    };
    let attempted = result.is_some();
    // @trace $派发通知
    trace!(attempted, delivered = result.as_ref().map(|r| r.is_ok()));
    let error = result.and_then(|r| r.err());
    let receipt = app
        .operation(
            notification_finish,
            json!({
                "sequence":event["sequence"],"finished_at":now(),"ok":error.is_none(),
                "error":error,"record_summary":attempted
            }),
        )
        .await?;
    if !receipt["summary_error"].is_null() {
        // @trace 通知结果已保存，更新摘要失败
        trace!();
    }
    Ok(true)
}

async fn system(app: &App, context: &Value) -> Delivery {
    let config = super::init::system_notification(app).await;
    let delivery = send_system(app, &config, context);
    let result = if config["mode"] != "function" && context["event_type"] == "execution_timeout" {
        timeout(Duration::from_secs(5), delivery)
            .await
            .unwrap_or_else(|_| Err("总超时告警发送超时，未自动重发".into()))
    } else {
        delivery.await
    };
    let summary = json!({
        "finished_at":now(), "mode":config["mode"], "event_type":context["event_type"],
        "execution_id":context["execution_id"], "account_id":context["account"]["id"],
        "ok":result.is_ok(), "error":result.as_ref().err()
    });
    if app
        .operation(notification_record_system, summary)
        .await
        .is_err()
    {
        // @trace 保存系统告警失败
        trace!();
    }
    result
}

async fn send_system(app: &App, config: &Value, context: &Value) -> Delivery {
    let key = config["key"].as_str().unwrap_or_default();
    if config["mode"] == "function" {
        return script_result(
            run_script(
                app,
                None,
                config["code"].as_str().unwrap_or_default(),
                Some(key),
                context.clone(),
            )
            .await,
        );
    }
    if key.is_empty() {
        return Err("未配置系统飞书 Webhook，系统告警未发送".into());
    }
    let ip = if context["event_type"] == "execution_timeout" {
        external_ip().await
    } else {
        String::new()
    };
    let card = cards::system(context, &ip, &display_time());
    post_card(key, card, 15).await
}

fn script_result(value: Result<Value>) -> Delivery {
    let result = value.map_err(|_| "通知函数调用失败")?;
    if result["ok"] == true {
        Ok(())
    } else {
        Err(result["error"]
            .as_str()
            .unwrap_or("通知函数运行失败")
            .to_owned())
    }
}

// 只共享静态声明，不保留历史脚本原文或可变的执行环境。
#[derive(Default)]
pub(super) struct Requirements(std::sync::Mutex<HashMap<[u8; 32], Value>>);

pub(super) async fn validate_notification(app: &App, code: &str) -> Result<()> {
    let names = requirements(app, code, !code.contains("NOTIFICATION_REQUIRES")).await?;
    if let Some(error) = names.get("error") {
        return Err(Error::invalid(error.clone()));
    }
    Ok(())
}

async fn requirements(app: &App, code: &str, trial: bool) -> Result<Value> {
    let hash: [u8; 32] = Sha256::digest(code).into();
    if let Some(names) = app.requirements.0.lock().unwrap().get(&hash) {
        return Ok(names.clone());
    }
    let names = app
        .python
        .call("notification_requirements", json!({"code":code}))
        .await?;
    if !trial && names.is_array() {
        app.requirements
            .0
            .lock()
            .unwrap()
            .insert(hash, names.clone());
    }
    Ok(names)
}

pub(super) async fn run_script(
    app: &App,
    account: Option<i64>,
    code: &str,
    key: Option<&str>,
    mut context: Value,
) -> Result<Value> {
    let seconds = if account.is_none()
        && context["event_type"] == "execution_timeout"
        && context["is_test"] != true
    {
        5
    } else {
        15
    };
    let deadline = now_us() + seconds * 1_000_000;
    let run = async {
        if let Some(id) = account.filter(|_| {
            context["event_type"] == "execution.finished" && code.contains("NOTIFICATION_REQUIRES")
        }) {
            let names = requirements(app, code, context["is_test"] == true).await?;
            let Some(names) = names.as_array() else {
                return Ok(names);
            };
            if !names.is_empty() {
                let daily = names.iter().any(|name| name == "daily_return");
                let history = names.iter().any(|name| name == "supplement_history");
                context = match app
                    .db(move |path| notification_context_data(path, id, context, daily, history))
                    .await
                {
                    Ok(value) => value,
                    Err(_) => {
                        // @trace 加载通知附加数据失败
                        trace!(daily, history);
                        let message = "加载通知附加数据失败";
                        return Ok(json!({"ok":false,"error":message}));
                    }
                };
            }
        }
        if let Some(id) = context["execution"]["broker_type"]
            .as_str()
            .or_else(|| context["account"]["broker_type"].as_str())
        {
            let plugins = app.plugins().await.unwrap_or(&Value::Null);
            if let Some(broker) = plugins["brokers"].get(id) {
                context["broker"] = json!({
                    "label": broker["label"],
                    "market_label": broker["market"]["label"].as_str().unwrap_or_default(),
                    "currency": broker["currency"],
                    "quantity_label": broker["units"]["quantity_label"],
                    "price_label": broker["units"]["price_label"],
                    "position_value_label": broker["ui"]["position_value_label"],
                });
            }
        }
        let mut request =
            json!({"code":code,"account_id":account,"key":key,"deadline_us":deadline});
        request["context"] = context;
        app.python.call("notification", request).await
    };
    match timeout(Duration::from_secs(seconds as u64), run).await {
        Ok(Ok(Value::Null)) | Err(_) => {
            // @trace 等待通知函数超时，未自动重发
            trace!(seconds);
            let message = format!("通知函数执行超时（{seconds} 秒），未自动重发");
            Ok(json!({"ok":false,"error":message}))
        }
        Ok(result) => {
            // @trace $通知函数
            trace!(ok = result.as_ref().ok().and_then(|v| v["ok"].as_bool()));
            result
        }
    }
}

async fn account(app: &App, event: &mut Value) -> Option<Delivery> {
    let context = event["context"].take();
    let code = event["code"].as_str().filter(|s| !s.is_empty())?;
    if event["event_type"] == "signal.calculated"
        && context["execution"]["trigger_source"] == "manual"
        && context["execution"]["status"] == "FAILED"
    {
        return None;
    }
    let key = event["feishu_key"].as_str();
    if builtin(app, code) {
        let key = key.unwrap_or_default();
        if key.is_empty() {
            return Some(Err("未配置飞书 Webhook，无法发送通知".into()));
        }
        return Some(default_card(app, key, &context).await);
    }
    let id = event["account_id"].as_i64().unwrap();
    Some(script_result(
        run_script(app, Some(id), code, key, context).await,
    ))
}

fn builtin(app: &App, code: &str) -> bool {
    code.trim()
        == app.config["default_account_notification_code"]
            .as_str()
            .unwrap()
            .trim()
}

pub(super) fn display_time() -> String {
    local(now_us()).format("%Y-%m-%d %H:%M:%S").to_string()
}

fn preview_time() -> String {
    local(now_us()).format("%Y-%m-%dT%H:%M:%S%.6f").to_string()
}

async fn default_card(app: &App, key: &str, context: &Value) -> Delivery {
    if context["event_type"] == "signal.calculated" {
        // 市场名称不可用时仍按市场代码发卡。
        let plugins = app.plugins().await.unwrap_or(&Value::Null);
        let card = signal::card(context, &plugins["brokers"])?;
        post_card(key, card, 15).await
    } else {
        post_card(key, cards::account(context)?, 10).await
    }
}

async fn external_ip() -> String {
    let Ok(client) = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
    else {
        return String::new();
    };
    for endpoint in [
        "https://ip.sb",
        "https://ifconfig.me",
        "https://ipinfo.io/ip",
        "http://myip.ipip.net",
        "http://ip.6655.com/ip.aspx",
    ] {
        let Ok(response) = client.get(endpoint).send().await else {
            continue;
        };
        if response.status() != 200 {
            continue;
        }
        let Ok(body) = response.text().await else {
            continue;
        };
        let mut ip = body.trim();
        if endpoint == "http://myip.ipip.net" {
            ip = ip
                .split(|c: char| !c.is_ascii_digit() && c != '.')
                .find(|s| s.contains('.'))
                .unwrap_or_default();
        }
        if ip.parse::<Ipv4Addr>().is_ok() {
            return ip.to_owned();
        }
    }
    String::new()
}

pub(super) async fn post_card(key: &str, card: Value, seconds: u64) -> Delivery {
    const NETWORK_ERROR: &str = "飞书请求失败，请检查网络和 Webhook 配置";
    // reqwest 的错误文本带有完整 URL，不把 Webhook 凭据写入通知摘要或返回给浏览器。
    let client = reqwest::Client::builder()
        .retry(reqwest::retry::never())
        .timeout(Duration::from_secs(seconds))
        .build()
        .map_err(|_| {
            // @trace 通知客户端初始化失败
            trace!();
            NETWORK_ERROR
        })?;
    let response = client
        .post(format!(
            "https://open.feishu.cn/open-apis/bot/v2/hook/{key}"
        ))
        .json(&json!({"msg_type":"interactive","card":card}))
        .send()
        .await
        .map_err(|e| {
            // @trace 未取得通知服务的响应
            trace!(timeout = e.is_timeout(), seconds);
            NETWORK_ERROR
        })?;
    let status = response.status().as_u16();
    if !response.status().is_success() {
        // @trace 飞书请求失败，HTTP {status}
        trace!(status);
        return Err(format!("飞书请求失败（HTTP {}）", status));
    }
    let reply: Value = response.json().await.map_err(|_| {
        // @trace 通知服务的响应无法解析
        trace!(status);
        "飞书返回了无法解析的响应"
    })?;
    if reply["code"] == 0 || reply["StatusMessage"] == "success" {
        // @trace 飞书已接受通知
        trace!(code = reply["code"].as_i64());
        return Ok(());
    }
    let code = reply["code"].as_i64();
    // @trace 飞书拒绝通知
    trace!(code);
    Err("飞书拒绝通知，请检查机器人设置和卡片内容".to_owned())
}

async fn webhook(State(app): State<App>, Path(id): Path<i64>) -> Result<Response> {
    let account = app.account(id).await?;
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        Json(json!({"feishu_key":account["feishu_key"]})),
    )
        .into_response())
}

async fn default_code(State(app): State<App>, Path(_): Path<i64>) -> Json<Value> {
    Json(json!({"code":app.config["default_account_notification_code"]}))
}

fn failure(message: &str) -> Json<Value> {
    Json(json!({"ok":false,"message":message,"error_line":null}))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Webhook {
    feishu_key: String,
}

async fn test_card(
    State(app): State<App>,
    Path(id): Path<i64>,
    Input(body): Input<Webhook>,
) -> Result<Json<Value>> {
    let account = app.account(id).await?;
    let mut key = body.feishu_key.trim();
    if key.is_empty() {
        key = account["feishu_key"].as_str().unwrap_or_default();
    }
    if key.is_empty() {
        // @trace 尚未设置通知地址
        trace!();
        return Ok(failure("请先配置飞书 Webhook"));
    }
    // 与账户页共用已连接进程的账本，不发起柜台查询，也不触发调仓。
    let session = axile_storage::account::config_key(
        account["broker_type"].as_str().unwrap(),
        &account["account_config"],
    )?;
    let assets_error = |status: tonic::Status| {
        if status.code() == tonic::Code::DeadlineExceeded {
            Error::new(504, "账户权益查询超时，请稍后重试")
        } else {
            Error::new(502, "账户权益查询失败，请检查交易接口连接")
        }
    };
    let process = app
        .manager()?
        .existing((id, session))
        .map_err(assets_error)?;
    let reply: Assets = process
        .call("GetAssets", Empty {}, Some(Duration::from_secs(30)))
        .await
        .map_err(assets_error)?;
    let assets = serde_json::to_value(reply.assets)
        .map_err(|_| Error::new(502, "账户权益查询失败，请检查交易接口连接"))?;
    let result = match cards::sample(&account, &assets, &display_time()) {
        Ok(card) => post_card(key, card, 15).await,
        Err(error) => Err(error),
    };
    Ok(match result {
        Ok(()) => {
            Json(json!({"ok":true,"message":"样例卡片已发送，请在群内确认。","error_line":null}))
        }
        Err(error) => failure(&error),
    })
}

#[derive(Default, Deserialize)]
enum PreviewKind {
    #[default]
    #[serde(rename = "execution.finished")]
    Execution,
    #[serde(rename = "supplement.cancelled")]
    Cancelled,
}

#[derive(Deserialize)]
struct Draft {
    code: String,
    #[serde(default)]
    event_type: PreviewKind,
    #[serde(default, deserialize_with = "explicit_key")]
    feishu_key: Option<Option<String>>,
}

// 省略时沿用账户密钥，显式 null 必须禁止使用已保存的密钥。
fn explicit_key<'de, D: Deserializer<'de>>(
    value: D,
) -> std::result::Result<Option<Option<String>>, D::Error> {
    Option::<String>::deserialize(value).map(Some)
}

async fn test_script(
    State(app): State<App>,
    Path(id): Path<i64>,
    Input(body): Input<Draft>,
) -> Result<Json<Value>> {
    let account = app.account(id).await?;
    let key = match body.feishu_key.as_ref() {
        Some(key) => key.as_deref(),
        None => account["feishu_key"].as_str(),
    };
    let default = builtin(&app, &body.code);
    if default && key.is_none_or(str::is_empty) {
        // @trace 尚未设置通知地址
        trace!();
        return Ok(failure("请返回基本信息页配置飞书 Webhook"));
    }
    let path = app.database()?;
    let mut preview = match tokio::task::spawn_blocking(move || {
        notification_preview(&path, &json!({"account_id":id,"now":preview_time()}))
    })
    .await?
    {
        Ok(Value::Null) => {
            // @trace 暂无执行记录，未试跑通知
            trace!();
            let message = "当前账户暂无执行记录，无法试跑通知";
            return Ok(failure(message));
        }
        Err(_) => {
            // @trace 无法读取试跑所需的执行快照
            trace!();
            return Ok(failure("无法读取最近一次执行快照"));
        }
        Ok(v) => v,
    };
    let mut context = preview["context"].take();
    context["is_test"] = json!(true);
    if context["execution"].is_object() {
        context["execution"]["is_test"] = json!(true);
        let record = &preview["record"];
        if !record.is_null() {
            context["event_type"] = json!("execution.finished");
            context["execution"]["id"] = record["execution_id"].clone();
            if context["execution"].get("notified_at").is_none() {
                context["execution"]["notified_at"] = record["created_at"].clone();
            }
        }
    }
    if matches!(body.event_type, PreviewKind::Cancelled) {
        let time = preview_time();
        context = json!({
            "event_id":"supplement:test:cancelled","event_type":"supplement.cancelled",
            "account":{"id":id,"name":account["name"]},"execution":null,"is_test":true,
            "supplement":{"group_id":"test","base_scheduled_at":time,"reason":"terminated",
                          "cancel_requested_at":time,"steps":[]},
            "last_execution":context,"last_execution_at":context["execution"]["notified_at"]
        });
    }
    const SUCCESS: &str = "已使用最近一次执行快照试跑成功";
    if default {
        let error = default_card(&app, key.unwrap(), &context).await.err();
        return Ok(Json(json!({
            "ok":error.is_none(),"message":error.as_deref().unwrap_or(SUCCESS),
            "error_line":null,"output":{"stdout":"","stderr":""}
        })));
    }
    let result = run_script(&app, Some(id), &body.code, key, context).await?;
    let message = if result["ok"] == true {
        SUCCESS
    } else {
        result["error"].as_str().unwrap_or("运行失败")
    };
    Ok(Json(
        json!({"ok":result["ok"],"message":message,"error_line":result["error_line"],
        "output":result["output"]}),
    ))
}
