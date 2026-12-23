//! 子进程、认证通道和常驻流共享一次握手的寿命。
use std::collections::HashMap;
use std::ffi::OsString;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use axile_storage::QuotaMirror;
use prost::bytes::Bytes;
use prost::Message;
use pyo3::FromPyObject;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::watch;
use tokio::time::timeout;
use tonic::Status;

use super::proto::Identity;
use super::rpc::Client;
use super::{streams, Manager, Slot};

/// 父进程与账户宿主共用同一份启动消息。
#[derive(Serialize, Deserialize)]
pub(crate) struct Hello {
    pub database: String,
    pub account_id: i64,
    pub token: String,
    pub socket: Option<String>,
    pub diagnostic: bool,
}

#[derive(FromPyObject)]
#[pyo3(from_item_all)]
pub(super) struct Options {
    executable: PathBuf,
    module: String,
    env: HashMap<OsString, OsString>,
    pub database: String,
    unix_socket: bool,
    pub diagnostic: bool,
}

pub(super) struct Process {
    pub identity: Identity,
    pub pid: u32,
    pub client: Client,
    pub mirror: QuotaMirror,
    pub stop: watch::Sender<Option<bool>>,
    exit: watch::Sender<Option<i32>>,
}

impl Options {
    pub fn spawn(&self, args: &[&str]) -> std::io::Result<Child> {
        Command::new(&self.executable)
            .args(["-m", &self.module])
            .args(args)
            .env_clear()
            .envs(&self.env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
    }

    pub async fn launch(
        &self,
        id: i64,
        prepared: Option<Child>,
    ) -> Result<(Arc<Process>, Child), Status> {
        let mut child = match prepared {
            Some(child) => child,
            None => self.spawn(&[])?,
        };
        let result = timeout(Duration::from_secs(15), self.bootstrap(&mut child, id))
            .await
            .unwrap_or_else(|_| Err(Status::deadline_exceeded("账户进程启动超时")));
        match result {
            Ok(process) => Ok((Arc::new(process), child)),
            Err(err) => {
                let _ = child.kill().await;
                Err(err)
            }
        }
    }

    async fn bootstrap(&self, child: &mut Child, id: i64) -> Result<Process, Status> {
        let pid = child.id().unwrap();
        let mut bytes = [0_u8; 32];
        getrandom::fill(&mut bytes).map_err(|e| Status::internal(e.to_string()))?;
        let token: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        let hello = Hello {
            token,
            database: self.database.clone(),
            account_id: id,
            diagnostic: self.diagnostic,
            socket: if self.unix_socket {
                let path = std::env::current_dir()?.join(format!("account-{pid}.sock"));
                Some(format!("unix:{}", path.display()))
            } else {
                None
            },
        };
        let mut data = serde_json::to_vec(&hello).map_err(super::internal)?;
        data.push(b'\n');
        child.stdin.as_mut().unwrap().write_all(&data).await?;
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap().take(4096))
            .read_line(&mut line)
            .await?;
        if line == "missing\n" {
            return Err(Status::not_found("账户不存在或已归档"));
        }
        let fields: Vec<_> = line.split_whitespace().collect();
        let [port, instance, config] = fields.as_slice() else {
            return Err(Status::internal(
                "账户进程启动失败，请检查数据库、插件或账户占用",
            ));
        };
        let endpoint = match hello.socket.as_deref() {
            Some(address) => address.to_owned(),
            None => format!(
                "http://127.0.0.1:{}",
                port.parse::<u16>()
                    .map_err(|_| Status::internal("无效账户端口"))?
            ),
        };
        let client = Client::connect(endpoint, &hello.token)
            .await
            .map_err(|e| Status::internal(e.to_string()))?;
        let data = client
            .unary(
                "/axile.account.v1.AccountService/Identify",
                Default::default(),
                false,
                Some(Duration::from_secs(5)),
            )
            .await?;
        let identity = Identity::decode(data).map_err(|_| Status::internal("无效账户身份"))?;
        if identity.protocol != crate::runtime::PROTOCOL_VERSION
            || identity.account_id != id
            || identity.instance_id != *instance
            || identity.config_key != *config
        {
            return Err(Status::internal("账户启动握手身份不匹配"));
        }
        Ok(Process {
            identity,
            pid,
            client,
            mirror: QuotaMirror::new(id),
            stop: watch::Sender::new(None),
            exit: watch::Sender::new(None),
        })
    }
}

impl Process {
    pub async fn unary(
        &self,
        path: &str,
        data: Bytes,
        web: bool,
        limit: Option<Duration>,
    ) -> Result<Bytes, Status> {
        tokio::select! {
            biased;
            _ = self.wait() => Err(Status::unavailable("账户进程已退出")),
            result = self.client.unary(path, data, web, limit) => result,
        }
    }

    pub async fn call<T: Message + Default>(
        &self,
        method: &str,
        request: impl Message,
        timeout: Option<Duration>,
    ) -> Result<T, Status> {
        let path = format!("/axile.account.v1.AccountService/{method}");
        let data = self
            .unary(&path, request.encode_to_vec().into(), false, timeout)
            .await?;
        T::decode(data).map_err(|_| Status::internal("无效账户响应"))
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

    pub async fn run(self: &Arc<Self>, mut child: Child, owner: &Arc<Manager>, slot: &Slot) {
        // Child::wait 会关闭自己持有的 stdin。停止时先释放常驻流，否则子进程会等它们退出。
        let stdin = child.stdin.take();
        let mut stop = self.stop.subscribe();
        let status = tokio::select! {
            result = child.wait() => Some(result),
            _ = stop.wait_for(Option::is_some) => None,
            _ = streams::mirror(self, owner) => unreachable!(),
            _ = slot.watch.run(self, &owner.events) => unreachable!(),
            _ = streams::signal_parameters(self, owner), if self.identity.signal_account => unreachable!(),
        };
        drop(stdin);
        let status = match status {
            Some(result) => result,
            None => {
                if *stop.borrow() == Some(true) {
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
        let code = status.ok().and_then(|s| s.code()).unwrap_or(-1);
        slot.watch.disconnect();
        self.exit.send_replace(Some(code));
    }
}
