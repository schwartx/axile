//! 活动配置保留在一把读写锁中。公开状态只拷贝前端需要的字段。
use super::{App, Error, Input, Json, Result, State, Value};
use crate::supervisor::server::broker;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::task::spawn_blocking;
use toml_edit::DocumentMut;

pub(super) async fn status(State(app): State<App>) -> Json<Value> {
    let settings = app.init.read().await;
    let mut values = json!({
        "sqlalchemy_database_configured": settings["sqlalchemy_database_uri"] != "",
        "exe_err_feishu_configured": settings["exe_err_feishu_key"] != ""
    });
    for field in [
        "system_execution_notification_mode",
        "system_execution_notification_code",
        "environment",
        "browser_title",
        "app_log_dir",
        "axile_log_rotation",
        "algorithm_modules",
        "algorithm_directories",
    ] {
        values[field] = settings[field].clone();
    }
    Json(
        json!({"configured":app.supervisor.is_some(), "environment":settings["environment"], "values":values}),
    )
}

pub(in crate::supervisor::server) async fn system_notification(app: &App) -> Value {
    let settings = app.init.read().await;
    json!({
        "key": settings["exe_err_feishu_key"],
        "mode": settings["system_execution_notification_mode"],
        "code": settings["system_execution_notification_code"]
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Title {
    browser_title: String,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
enum Mode {
    #[default]
    Default,
    Function,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Alert {
    exe_err_feishu_key: Option<String>,
    #[serde(default)]
    system_execution_notification_mode: Mode,
    system_execution_notification_code: Option<String>,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
enum Environment {
    #[default]
    Local,
    Staging,
    Production,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Setup {
    sqlalchemy_database_uri: Option<String>,
    exe_err_feishu_key: Option<String>,
    system_execution_notification_mode: Option<Mode>,
    system_execution_notification_code: Option<String>,
    #[serde(default)]
    environment: Environment,
    #[serde(default = "default_logs")]
    app_log_dir: String,
    #[serde(default = "default_rotation")]
    axile_log_rotation: String,
    #[serde(default)]
    algorithm_modules: Vec<String>,
    #[serde(default)]
    algorithm_directories: Vec<String>,
}

fn default_logs() -> String {
    "./logs".into()
}
fn default_rotation() -> String {
    "1 day".into()
}

pub(super) async fn browser_title(
    State(app): State<App>,
    Input(body): Input<Title>,
) -> Result<Json<Value>> {
    if body.browser_title.chars().count() > 120 {
        return Err(Error::invalid("浏览器标签标题不能超过 120 个字符"));
    }
    update(
        app,
        json!({"browser_title":body.browser_title.trim()}),
        false,
    )
    .await?;
    Ok(super::result(true, "浏览器标签标题已保存，无需重启服务。"))
}

pub(super) async fn execution_alert(
    State(app): State<App>,
    Input(body): Input<Alert>,
) -> Result<Json<Value>> {
    update(app, json!(body), false).await?;
    Ok(super::result(true, "执行告警配置已保存并立即生效。"))
}

pub(super) async fn save(State(app): State<App>, Input(body): Input<Setup>) -> Result<Json<Value>> {
    update(app, json!(body), true).await?;
    Ok(super::result(true, "配置已保存，服务正在重启……"))
}

fn config_path(app: &App) -> PathBuf {
    PathBuf::from(app.config["config_path"].as_str().unwrap())
}

async fn update(app: App, mut values: Value, restart: bool) -> Result<()> {
    // 浏览器断开后，写入与更新快照仍持有同一把锁直到完成。
    app.jobs
        .in_flight
        .clone()
        .spawn(async move {
            let mut settings = app.init.write().await;
            if !restart && app.supervisor.is_none() {
                return Err(Error::new(409, "系统尚未完成初始化，请先完成初始化配置"));
            }
            for (field, value) in values.as_object_mut().unwrap() {
                if value.is_null() {
                    *value = settings[field].clone();
                }
            }
            if values["system_execution_notification_mode"] == "function" {
                app.python
                    .invoke(
                        "init.validate_notification",
                        json!({
                            "code":values["system_execution_notification_code"]
                        }),
                    )
                    .await?;
            }
            if restart {
                values["browser_title"] = settings["browser_title"].clone();
                values["time_check_first_run"] =
                    json!(app.supervisor.is_none() || settings["time_check_first_run"] == true);
            }
            let path = config_path(&app);
            let values = spawn_blocking(move || persist(&path, values, restart)).await??;
            if restart {
                // 向导先收到保存响应，再交由外部 supervisor 启动新进程。
                let stop = app.stop.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    stop.cancel();
                });
            } else {
                for (field, value) in values.as_object().unwrap() {
                    settings[field] = value.clone();
                }
            }
            Ok(())
        })
        .await?
}

fn validate_setup(values: &Value) -> Result<()> {
    let uri = values["sqlalchemy_database_uri"].as_str().unwrap();
    if !reqwest::Url::parse(uri).is_ok_and(|u| u.scheme() == "sqlite+aiosqlite") {
        return Err(Error::invalid(
            "数据库地址不合法：数据库地址必须使用 sqlite+aiosqlite 协议",
        ));
    }
    for path in values["algorithm_directories"].as_array().unwrap() {
        let dir = path.as_str().unwrap();
        let preview = broker::scan(dir).map_err(|err| {
            Error::invalid(format!(
                "算法目录不可用：{dir} {}",
                err.1.as_str().unwrap_or("无法读取")
            ))
        })?;
        let discovery = &preview["discovery"];
        if let Some(issue) = discovery["issues"].get(0) {
            return Err(Error::invalid(format!(
                "算法目录不可用：{dir} / {}：{}",
                issue["file"].as_str().unwrap(),
                issue["message"].as_str().unwrap()
            )));
        }
        if discovery["can_use"] != true {
            return Err(Error::invalid(format!(
                "算法目录不可用：{dir} 当前层没有发现算法，请进入存放算法脚本的子目录"
            )));
        }
    }
    Ok(())
}

fn write_error(error: std::io::Error) -> Error {
    Error::new(500, format!("写入配置文件失败：{error}"))
}

fn read_document(path: &Path) -> Result<DocumentMut> {
    let source = fs::read_to_string(path).map_err(write_error)?;
    // 解析错误包含原文，不能把配置凭据写入响应或日志。
    source
        .parse()
        .map_err(|_| Error::new(500, "写入配置文件失败：配置文件格式错误"))
}

fn write_document(path: &Path, contents: String) -> Result<()> {
    let mut file = tempfile::NamedTempFile::new_in(path.parent().unwrap()).map_err(write_error)?;
    file.write_all(contents.as_bytes()).map_err(write_error)?;
    file.as_file().sync_all().map_err(write_error)?;
    file.persist(path).map_err(|e| write_error(e.error))?;
    Ok(())
}

fn persist(path: &Path, values: Value, replace: bool) -> Result<Value> {
    let fields = toml_edit::ser::to_document(&values).map_err(Error::internal)?;
    let text = if replace {
        validate_setup(&values)?;
        format!("# 本文件由 axile 初始化向导生成并维护，请勿手工编辑。\n# 如需修改配置，请通过 Web 初始化向导重新保存。\n{fields}")
    } else {
        let mut current = read_document(path)?;
        for (key, field) in fields.iter() {
            current[key] = field.clone();
        }
        current.to_string()
    };
    write_document(path, text)?;
    Ok(values)
}

pub(in crate::supervisor::server) async fn register_algorithms(
    app: &App,
    source_root: PathBuf,
    roots: Value,
) -> Result<()> {
    let _write = app.init.write().await;
    let path = config_path(app);
    spawn_blocking(move || {
        // 仅替换本来源，保留本次启动以来其他导入包已落盘的目录。脚本到重启时才加载。
        let mut current = read_document(&path)?;
        let prior = current
            .get("algorithm_directories")
            .and_then(|item| item.as_array())
            .into_iter()
            .flatten()
            .filter_map(|item| item.as_str())
            .filter(|dir| !Path::new(dir).starts_with(&source_root));
        let new = roots
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item.as_str().unwrap());
        let mut seen = std::collections::HashSet::new();
        let dirs: toml_edit::Array = prior.chain(new).filter(|dir| seen.insert(*dir)).collect();
        current["algorithm_directories"] = toml_edit::value(dirs);
        write_document(&path, current.to_string())
    })
    .await?
}
