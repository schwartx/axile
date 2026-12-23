//! 活动配置保留在一把读写锁中。公开状态只拷贝前端需要的字段。
use super::{App, Error, Input, Json, Result, State, Value};
use crate::supervisor::server::broker;
use pyo3::{exceptions::PyValueError, prelude::*};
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

/// 启动和向导使用同一套字段与取值规则。仅启动时补全缺省值。
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
#[pyclass(module = "axile.shared._native._core")]
pub(crate) struct Settings {
    #[serde(skip)]
    startup: PathBuf,
    #[serde(flatten)]
    setup: Setup,
    #[serde(default)]
    #[pyo3(get)]
    browser_title: String,
    #[serde(default)]
    #[pyo3(get)]
    pub(crate) time_check_first_run: bool,
}

#[pymethods]
impl Settings {
    #[new]
    fn load(path: PathBuf) -> PyResult<Self> {
        let source = match fs::read_to_string(path) {
            Ok(source) => source,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(e.into()),
        };
        // TOML 解析错误可能包含密钥原文，只返回位置。
        let mut settings: Self = toml_edit::de::from_str(&source).map_err(|err| {
            let line = err.span().map_or(1, |s| {
                1 + source.as_bytes()[..s.start]
                    .iter()
                    .filter(|b| **b == b'\n')
                    .count()
            });
            PyValueError::new_err(format!("配置文件格式或字段无效，位置约在第 {line} 行"))
        })?;
        settings.startup = std::env::current_dir()?;
        if settings.browser_title.chars().count() > 120 {
            return Err(PyValueError::new_err("浏览器标题不能超过 120 个字符"));
        }
        let setup = &mut settings.setup;
        let uri = setup
            .sqlalchemy_database_uri
            .get_or_insert_with(|| "sqlite+aiosqlite:///./axile.db".into());
        if !valid_database(uri) {
            return Err(PyValueError::new_err(
                "数据库地址必须使用 sqlite+aiosqlite 协议",
            ));
        }
        setup.exe_err_feishu_key.get_or_insert_default();
        setup
            .system_execution_notification_mode
            .get_or_insert_default();
        setup
            .system_execution_notification_code
            .get_or_insert_default();
        Ok(settings)
    }

    #[getter]
    fn environment(&self) -> &'static str {
        match self.setup.environment {
            Environment::Local => "local",
            Environment::Staging => "staging",
            Environment::Production => "production",
        }
    }

    #[getter]
    fn sqlalchemy_database_uri(&self) -> &str {
        self.setup.sqlalchemy_database_uri.as_deref().unwrap()
    }

    /// SDK 可以切换工作目录。数据库始终相对于进程启动目录解析。
    #[getter]
    fn database_path(&self) -> PyResult<PathBuf> {
        let path = self
            .sqlalchemy_database_uri()
            .strip_prefix("sqlite+aiosqlite:///")
            .and_then(|value| value.split('?').next())
            .filter(|value| !value.is_empty() && *value != ":memory:")
            .ok_or_else(|| PyValueError::new_err("账户服务需要 SQLite 文件数据库"))?;
        Ok(self.startup.join(path))
    }

    #[setter]
    fn set_sqlalchemy_database_uri(&mut self, uri: String) -> PyResult<()> {
        if !valid_database(&uri) {
            return Err(PyValueError::new_err(
                "数据库地址必须使用 sqlite+aiosqlite 协议",
            ));
        }
        self.setup.sqlalchemy_database_uri = Some(uri);
        Ok(())
    }

    #[getter]
    pub(crate) fn app_log_dir(&self) -> PathBuf {
        self.setup.app_log_dir.clone().into()
    }

    #[getter]
    fn axile_log_rotation(&self) -> &str {
        &self.setup.axile_log_rotation
    }

    #[getter]
    fn algorithm_modules(&self) -> Vec<String> {
        self.setup.algorithm_modules.clone()
    }

    #[getter]
    fn algorithm_directories(&self) -> Vec<String> {
        self.setup.algorithm_directories.clone()
    }

    #[getter]
    fn notify_timeout(&self) -> bool {
        matches!(
            self.setup.system_execution_notification_mode,
            Some(Mode::Function)
        ) || !self
            .setup
            .exe_err_feishu_key
            .as_deref()
            .unwrap_or_default()
            .is_empty()
    }
}

fn valid_database(uri: &str) -> bool {
    reqwest::Url::parse(uri).is_ok_and(|u| u.scheme() == "sqlite+aiosqlite")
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
                    .call(
                        "validate_notification",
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
    if !valid_database(uri) {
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
