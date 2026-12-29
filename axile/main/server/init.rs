//! The wizard can run without a database or an account supervisor.
use crate::supervisor::server::params::Input;
use std::collections::BTreeMap;

use axum::{
    extract::State,
    routing::{get, patch, post},
    Json, Router,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::{
    notifications::{display_time, post_card},
    App, Error, Result,
};
use crate::{runtime::clock::local, supervisor::now_us};

mod config;
pub(crate) use config::Settings;
use config::{browser_title, execution_alert, save, status};
pub(super) use config::{register_algorithms, system_notification};

pub(super) fn routes() -> Router<App> {
    Router::new()
        .route("/init/status", get(status))
        .route("/init/test-db", post(test_database))
        .route("/init/test-feishu", post(test_feishu))
        .route("/init/browser-title", patch(browser_title))
        .route("/init/execution-alert", patch(execution_alert))
        .route(
            "/init/execution-alert/function/default",
            get(default_notification),
        )
        .route(
            "/init/execution-alert/function/test",
            post(test_notification),
        )
        .route("/init/execution-alert/result", get(notification_result))
        .route("/init/save", post(save))
}

fn result(ok: bool, message: impl Into<String>) -> Json<Value> {
    Json(json!({"ok":ok, "message":message.into()}))
}

#[derive(Deserialize)]
struct Database {
    uri: String,
}

fn sqlite_bool(value: &str) -> std::result::Result<bool, String> {
    match value.trim().to_ascii_lowercase().as_str() {
        "true" | "yes" | "on" | "y" | "t" | "1" => Ok(true),
        "false" | "no" | "off" | "n" | "f" | "0" => Ok(false),
        _ => Err("无效的 SQLite 布尔参数".into()),
    }
}

// The DSN accepts local paths, including literal '#' characters and SQLite file: URIs.
fn probe(uri: &str) -> std::result::Result<(), String> {
    let dsn = uri
        .strip_prefix("sqlite+aiosqlite://")
        .ok_or("数据库地址必须使用 sqlite+aiosqlite 协议")?;
    let (path, query) = dsn.split_once('?').unwrap_or((dsn, ""));
    if !path.is_empty() && !path.starts_with('/') {
        // @trace 数据库地址必须指向本地文件
        trace!();
        return Err("SQLite 地址不能包含主机或认证信息".into());
    }
    let mut path = path.strip_prefix('/').unwrap_or(path).to_owned();
    let mut params: BTreeMap<_, _> = form_urlencoded::parse(query.as_bytes())
        .filter(|(_, value)| !value.is_empty())
        .collect();
    let use_uri = params
        .remove("uri")
        .map(|v| sqlite_bool(&v))
        .transpose()?
        .unwrap_or(false);
    let timeout = params
        .remove("timeout")
        .map(|v| v.trim().parse::<f64>())
        .transpose()
        .map_err(|_| "无效的 SQLite timeout")?
        .unwrap_or(5.0);
    if !timeout.is_finite() {
        return Err("无效的 SQLite timeout".into());
    }
    if let Some(value) = params.remove("check_same_thread") {
        sqlite_bool(&value)?;
    }
    for key in ["detect_types", "cached_statements"] {
        if let Some(value) = params.remove(key) {
            value
                .trim()
                .parse::<i64>()
                .map_err(|_| format!("无效的 SQLite {key}"))?;
        }
    }
    if let Some(isolation) = params.remove("isolation_level") {
        if !matches!(
            isolation.to_ascii_uppercase().as_str(),
            "DEFERRED" | "IMMEDIATE" | "EXCLUSIVE"
        ) {
            return Err("无效的 SQLite isolation_level".into());
        }
    }
    if use_uri {
        if path.is_empty() {
            return Err("SQLite URI 缺少数据库路径".into());
        }
        for (i, (key, value)) in params.into_iter().enumerate() {
            path.push(if i == 0 { '?' } else { '&' });
            path.push_str(&format!("{key}={value}"));
        }
    } else if path.is_empty() {
        path = ":memory:".into();
    } else if path != ":memory:" {
        path = std::path::absolute(path)
            .map_err(|_| "无法解析 SQLite 文件路径")?
            .to_string_lossy()
            .into_owned();
    }
    axile_storage::server::database_probe(
        &path,
        &json!({"uri": use_uri, "timeout": timeout.max(0.0)}),
    )
    .map(|_| ())
    .map_err(|_| {
        // @trace 数据库访问测试未通过，请检查路径和权限
        trace!();
        "请检查 SQLite 文件路径和读写权限".into()
    })
}

async fn test_database(Input(body): Input<Database>) -> Result<Json<Value>> {
    // A temporary probe must never acquire the production database pool.
    let probe = tokio::task::spawn_blocking(crate::runtime::trace::Operation::capture(move || {
        probe(&body.uri)
    }))
    .await?;
    Ok(match probe {
        Ok(()) => {
            // @trace 数据库连接测试通过
            trace!();
            result(true, "数据库连接成功")
        }
        Err(e) => {
            // @trace 数据库连接测试失败
            trace!();
            result(false, format!("数据库连接失败：{e}"))
        }
    })
}

#[derive(Deserialize)]
struct Feishu {
    key: Option<String>,
}

async fn selected_key(app: &App, key: Option<String>) -> String {
    match key {
        Some(value) => value,
        None => app.init.read().await["exe_err_feishu_key"]
            .as_str()
            .unwrap()
            .to_owned(),
    }
}

async fn test_feishu(State(app): State<App>, Input(body): Input<Feishu>) -> Result<Json<Value>> {
    let key = selected_key(&app, body.key).await;
    let key = key.trim();
    if key.is_empty() {
        // @trace 未配置通知地址，未发送测试消息
        trace!();
        return Ok(result(false, "请先填写飞书机器人 key"));
    }
    let message = format!(
        "若你在群里看到这张卡片，说明**执行错误告警**的飞书机器人 key 配置正确。\n\n\
        **⏰ 测试时间:** {}\n\n此为 axile 系统配置向导发出的联通测试，可忽略。",
        display_time()
    );
    let card = json!({
        "header": {"title":{"tag":"plain_text","content":"🔔 axile 告警联通测试"},"template":"blue"},
        "elements": [{"tag":"markdown","content":message}]
    });
    Ok(match post_card(key, card, 15).await {
        Ok(()) => result(true, "测试卡片已发送，请在飞书群确认是否收到。"),
        Err(e) => result(false, e),
    })
}

async fn default_notification(State(app): State<App>) -> Json<Value> {
    Json(json!({"code": app.config["default_system_notification_code"]}))
}

#[derive(Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Sample {
    #[default]
    ExecutionError,
    ExecutionTimeout,
    AccountConnectionFailure,
    #[serde(rename = "account_control.warning")]
    Quota,
}

#[derive(Deserialize)]
struct Trial {
    code: String,
    key: Option<String>,
    #[serde(default)]
    event_type: Sample,
}

fn sample_context(event: Sample) -> Value {
    let now = local(now_us());
    let mut context = json!({
        "event_id":format!("system:{}", uuid::Uuid::new_v4().simple()),
        "event_type":event,
        "execution_id":null,
        "occurred_at": now.naive_local().format("%Y-%m-%dT%H:%M:%S%.6f").to_string(),
        "account":{"id":0,"name":"样例账户"},
        "is_test":true,
        "error":null,
    });
    if matches!(event, Sample::Quota) {
        context["quota"] = json!({
            "operation":"place_order","control_date":now.date_naive().to_string(),
            "timezone":"Asia/Shanghai","used":400,"limit":500,"warning_percent":80,
            "threshold_count":400,"remaining":100,"source":"axile_local_allowed"
        });
    } else if matches!(event, Sample::AccountConnectionFailure) {
        context["error"] = json!({
            "type":"AccountConnectionFailure","message":"样例账户连接不可用","traceback":""
        });
    } else {
        let message = if matches!(event, Sample::ExecutionTimeout) {
            "样例执行超时"
        } else {
            "样例执行异常"
        };
        context["error"] = json!({
            "type":"RuntimeError","message":message,"traceback":""
        });
    }
    context
}

async fn test_notification(
    State(app): State<App>,
    Input(body): Input<Trial>,
) -> Result<Json<Value>> {
    let key = selected_key(&app, body.key).await;
    let result = super::notifications::run_script(
        &app,
        None,
        &body.code,
        Some(&key),
        sample_context(body.event_type),
    )
    .await?;
    let message = if result["ok"] == true {
        "样例函数运行成功"
    } else {
        result["error"].as_str().unwrap_or("运行失败")
    };
    Ok(Json(json!({
        "ok":result["ok"], "message":message, "error_line":result["error_line"],
        "output":result["output"]
    })))
}

async fn notification_result(State(app): State<App>) -> Result<Json<Value>> {
    if app.supervisor.is_none() {
        return Err(Error::new(409, "系统尚未完成初始化"));
    }
    Ok(Json(
        app.operation(axile_storage::server::system_notification, json!({}))
            .await?,
    ))
}
