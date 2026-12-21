//! 子进程、认证通道和常驻流共享一次握手的寿命。
use std::collections::HashMap;
use std::ffi::OsString;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use axile_storage::QuotaMirror;
use prost::Message;
use pyo3::exceptions::{PyChildProcessError, PyLookupError, PyTimeoutError, PyValueError};
use pyo3::prelude::*;
use pyo3_async_runtimes::tokio::future_into_py;
use serde_json::json;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::watch;
use tokio::time::timeout;
use tonic::Status;

use super::proto::Identity;
use super::rpc::{error, Client};
use super::streams::{self, Catalog, Events, Subscription, Watch};

#[derive(FromPyObject)]
#[pyo3(from_item_all)]
pub(super) struct Options {
    executable: PathBuf,
    module: String,
    env: HashMap<OsString, OsString>,
    database: String,
    token: String,
    protocol: u32,
    unix_socket: bool,
    pub diagnostic: bool,
}

pub(super) struct Process {
    pub identity: Identity,
    pid: u32,
    pub client: Client,
    mirror: QuotaMirror,
    watch: Arc<Watch>,
    events: Events,
    pub stop: watch::Sender<Option<bool>>,
    exit: watch::Sender<Option<i32>>,
}

impl Options {
    pub async fn launch(&self, id: i64) -> PyResult<(Arc<Process>, Child)> {
        let mut child = Command::new(&self.executable)
            .args(["-m", &self.module, "--account-id", &id.to_string()])
            .env_clear()
            .envs(&self.env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        let result = timeout(Duration::from_secs(15), self.bootstrap(&mut child, id))
            .await
            .unwrap_or_else(|_| Err(PyTimeoutError::new_err("账户进程启动超时")));
        match result {
            Ok(process) => Ok((Arc::new(process), child)),
            Err(err) => {
                let _ = child.kill().await;
                Err(err)
            }
        }
    }

    async fn bootstrap(&self, child: &mut Child, id: i64) -> PyResult<Process> {
        let pid = child.id().unwrap();
        let mut hello = json!({"token": self.token, "database": self.database});
        if self.diagnostic {
            hello["diagnostic"] = json!(true);
        }
        if self.unix_socket {
            let path = std::env::current_dir()?.join(format!("account-{pid}.sock"));
            hello["socket"] = json!(format!("unix:{}", path.display()));
        }
        child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(format!("{hello}\n").as_bytes())
            .await?;
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap().take(4096))
            .read_line(&mut line)
            .await?;
        if line == "missing\n" {
            return Err(PyLookupError::new_err("账户不存在或已归档"));
        }
        let fields: Vec<_> = line.split_whitespace().collect();
        let [port, instance, config] = fields.as_slice() else {
            return Err(PyChildProcessError::new_err(
                "账户进程启动失败，请检查数据库、插件或账户占用",
            ));
        };
        let endpoint = match hello["socket"].as_str() {
            Some(address) => address.to_owned(),
            None => format!(
                "http://127.0.0.1:{}",
                port.parse::<u16>()
                    .map_err(|_| PyChildProcessError::new_err("无效账户端口"))?
            ),
        };
        let client = Client::connect(endpoint, &self.token)
            .await
            .map_err(|e| PyChildProcessError::new_err(e.to_string()))?;
        let data = client
            .unary(
                "/axile.account.v1.AccountService/Identify",
                Default::default(),
                false,
                Some(Duration::from_secs(5)),
            )
            .await
            .map_err(error)?;
        let identity =
            Identity::decode(data).map_err(|_| PyChildProcessError::new_err("无效账户身份"))?;
        if identity.protocol != self.protocol
            || identity.account_id != id
            || identity.instance_id != *instance
            || identity.config_key != *config
        {
            return Err(PyChildProcessError::new_err("账户启动握手身份不匹配"));
        }
        Ok(Process {
            identity,
            pid,
            client,
            mirror: QuotaMirror::new(id, instance.to_string()),
            watch: Arc::default(),
            events: Events::default(),
            stop: watch::Sender::new(None),
            exit: watch::Sender::new(None),
        })
    }
}

impl Process {
    pub async fn unary(
        &self,
        path: &str,
        data: Vec<u8>,
        web: bool,
        timeout: Option<f64>,
    ) -> PyResult<Vec<u8>> {
        let limit = timeout
            .map(Duration::try_from_secs_f64)
            .transpose()
            .map_err(|_| PyValueError::new_err("无效 RPC 超时"))?;
        tokio::select! {
            biased;
            _ = self.wait() => Err(error(Status::unavailable("账户进程已退出"))),
            result = self.client.unary(path, data.into(), web, limit) => result.map(|data| data.to_vec()).map_err(error),
        }
    }

    pub fn alive(&self) -> bool {
        self.exit.borrow().is_none()
    }

    pub fn stopping(&self) -> bool {
        self.stop.borrow().is_some()
    }

    pub async fn wait(&self) -> i32 {
        let mut exit = self.exit.subscribe();
        let code = *exit.wait_for(Option::is_some).await.unwrap();
        code.unwrap()
    }

    pub async fn run(&self, mut child: Child) {
        let code = tokio::select! {
            code = self.wait_child(&mut child) => code,
            _ = streams::mirror(&self.client, &self.mirror, &self.events) => unreachable!(),
            _ = self.watch.run(&self.client, &self.events) => unreachable!(),
        };
        self.exit.send_replace(Some(code));
        self.watch.clear();
    }

    async fn wait_child(&self, child: &mut Child) -> i32 {
        // Child::wait 会关闭自己持有的 stdin。父进程存活期间必须单独保留该管道。
        let stdin = child.stdin.take();
        let mut stop = self.stop.subscribe();
        let status = tokio::select! {
            result = child.wait() => result,
            force = async { *stop.wait_for(Option::is_some).await.unwrap() == Some(true) } => {
                drop(stdin);
                if force {
                    let _ = child.start_kill();
                }
                match timeout(Duration::from_secs(20), child.wait()).await {
                    Ok(result) => result,
                    Err(_) => {
                        let _ = child.start_kill();
                        child.wait().await
                    }
                }
            }
        };
        status.ok().and_then(|s| s.code()).unwrap_or(-1)
    }
}

#[pyclass(frozen)]
pub(super) struct AccountChannel(pub Arc<Process>);

#[pymethods]
impl AccountChannel {
    #[getter]
    fn pid(&self) -> u32 {
        self.0.pid
    }
    #[getter]
    fn identity(&self) -> (i64, &str, &str) {
        let id = &self.0.identity;
        (id.account_id, &id.config_key, &id.instance_id)
    }
    #[getter]
    fn mirror(&self) -> QuotaMirror {
        self.0.mirror.clone()
    }

    fn alive(&self) -> bool {
        self.0.alive()
    }

    fn unary<'py>(
        &self,
        py: Python<'py>,
        path: String,
        data: Vec<u8>,
        timeout: Option<f64>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let process = self.0.clone();
        future_into_py(py, async move {
            process.unary(&path, data, false, timeout).await
        })
    }

    // 共享目录在自己的查询线程同步等待，无需转投 Python 事件循环。
    fn instruments(
        &self,
        py: Python<'_>,
        request: Vec<u8>,
        timeout: Option<f64>,
    ) -> PyResult<Vec<u8>> {
        py.detach(|| {
            pyo3_async_runtimes::tokio::get_runtime().block_on(self.0.unary(
                "/axile.account.v1.AccountService/GetInstruments",
                request,
                false,
                timeout,
            ))
        })
    }

    fn events<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let process = self.0.clone();
        future_into_py(py, async move { Ok(process.events.read().await) })
    }

    fn subscribe(&self, payload: Vec<u8>) -> Subscription {
        let subscription = self.0.watch.subscribe(payload);
        if !self.0.alive() {
            subscription.close();
        }
        subscription
    }
    fn invalidate(&self, source: String) {
        self.0.watch.invalidate(source)
    }

    fn catalog<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        future_into_py(py, Catalog::open(self.0.client.clone()))
    }
}
