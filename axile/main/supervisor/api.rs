//! CLI 的账户进程入口。HTTP 请求直接借用 Manager，不经 Python 代理。
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axile_storage::python::json_to_py;
use pyo3::prelude::*;
use pyo3_async_runtimes::tokio::future_into_py;
use serde_json::{json, Value};
use tokio::{sync::watch, task::JoinSet};
use tonic::Status;

use super::process::{Options, Process};
use super::proto::*;
use super::{catalog, internal, quota, rpc, transaction, Manager, Result};

type Session = (i64, String);
type Awaitable<'py> = PyResult<Bound<'py, PyAny>>;
const DEFAULT: Option<Duration> = Some(Duration::from_secs(30));

fn duration(seconds: f64) -> Result<Duration> {
    Duration::try_from_secs_f64(seconds).map_err(|_| Status::invalid_argument("无效 RPC 超时"))
}

fn value(data: &[u8]) -> Result<Value> {
    serde_json::from_slice(data).map_err(internal)
}

fn output(data: Result<Value>) -> PyResult<Py<PyAny>> {
    let data = data.map_err(rpc::error)?;
    Python::attach(|py| json_to_py(py, &data))
}

impl Manager {
    pub(super) fn existing(&self, (id, key): Session) -> Result<Arc<Process>> {
        self.current(id)
            .filter(|p| p.identity.config_key == key)
            .ok_or_else(|| Status::failed_precondition("账户尚未连接或会话未就绪，请先连接账户"))
    }

    pub(super) fn sessions(&self) -> Value {
        let mut sessions = json!({});
        for (id, process) in self.running() {
            sessions[id.to_string()] = json!({
                "config_key":process.identity.config_key,
                "connection":{"worker_alive":true,"status":"unknown"}
            });
        }
        sessions
    }

    pub(super) async fn schedule_idle(&self) -> Result<bool> {
        let ids = self.resident_ids().await?;
        let active = self.running();
        if ids.iter().any(|id| !active.contains_key(id))
            || self
                .slots
                .lock()
                .unwrap()
                .iter()
                .any(|(id, slot)| slot.resident().is_some() && !active.contains_key(id))
        {
            return Ok(false);
        }
        let mut tasks = JoinSet::new();
        for process in active.into_values() {
            tasks.spawn(async move {
                process
                    .call::<IdleWindow>("ScheduleIdle", Empty {}, Some(Duration::from_secs(2)))
                    .await
                    .is_ok_and(|v| v.idle)
            });
        }
        while let Some(result) = tasks.join_next().await {
            if !matches!(result, Ok(true)) {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

#[pyclass(frozen)]
pub(super) struct AccountSupervisor(pub(super) Arc<Manager>);

#[pymethods]
impl AccountSupervisor {
    #[new]
    #[pyo3(signature = (options, private_rules=None))]
    fn new(
        py: Python<'_>,
        options: Options,
        private_rules: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Self> {
        if !options.diagnostic {
            let mut request = json!({});
            if let Some(rules) = private_rules {
                request["private_rules"] = crate::bindings::codec::payload(rules)?;
            }
            py.detach(|| axile_storage::server::migration_upgrade(&options.database, &request))
                .map_err(axile_storage::python::raise)?;
        }
        Ok(Self(Arc::new(Manager {
            options,
            slots: Mutex::default(),
            closed: false.into(),
            events: Default::default(),
            quota: quota::Monitor::new(),
            catalog_timeout: catalog::source_timeout()?,
            directory: watch::Sender::new(()),
            sampling: Mutex::default(),
        })))
    }

    fn shutdown<'py>(&self, py: Python<'py>) -> Awaitable<'py> {
        let owner = self.0.clone();
        future_into_py(py, async move {
            if owner.open() {
                transaction(owner.shutdown()).await.map_err(rpc::error)?;
            }
            Ok(())
        })
    }

    fn diagnose<'py>(&self, py: Python<'py>, id: i64, connect: bool) -> Awaitable<'py> {
        let owner = self.0.clone();
        future_into_py(py, async move {
            let process = owner.resolve(id, true).await.map_err(rpc::error)?;
            let identity = &process.identity;
            let mut data = json!({"account_id":id,"instance_id":identity.instance_id,"protocol":identity.protocol,"pid":process.pid});
            if connect {
                let reply: Connection = process
                    .call(
                        "Connect",
                        ConnectRequest {
                            force: true,
                            ..Default::default()
                        },
                        None,
                    )
                    .await
                    .map_err(rpc::error)?;
                data["ready"] = json!(reply.ready);
            }
            output(Ok(data))
        })
    }

    fn instance_id(&self, id: i64) -> Option<String> {
        self.0.current(id).map(|p| p.identity.instance_id.clone())
    }

    // 外部发行版可注册自己的 RPC。回放的资金和持仓属于原实例，不能跨实例继续。
    fn call_extension<'py>(
        &self,
        py: Python<'py>,
        id: i64,
        instance: String,
        path: String,
        data: Vec<u8>,
        timeout: f64,
    ) -> Awaitable<'py> {
        let process = self
            .0
            .current(id)
            .filter(|p| p.identity.instance_id == instance);
        future_into_py(py, async move {
            let p = process.ok_or_else(|| rpc::error(Status::unavailable("账户进程已切换")))?;
            p.unary(
                &path,
                data.into(),
                false,
                Some(duration(timeout).map_err(rpc::error)?),
            )
            .await
            .map(|b| b.to_vec())
            .map_err(rpc::error)
        })
    }

    fn update_config<'py>(
        &self,
        py: Python<'py>,
        id: i64,
        patch_json: Vec<u8>,
        timeout: f64,
    ) -> Awaitable<'py> {
        let owner = self.0.clone();
        future_into_py(py, async move {
            output(
                async {
                    let process = owner.resolve(id, true).await?;
                    let limit = Some(duration(timeout)?);
                    let receipt: ConfigReceipt = process
                        .call("UpdateConfig", ConfigUpdate { patch_json }, limit)
                        .await?;
                    let result: CommandResult = process.call("WaitConfig", receipt, limit).await?;
                    value(&result.result_json)
                }
                .await,
            )
        })
    }

    fn get_assets<'py>(&self, py: Python<'py>, account: Session) -> Awaitable<'py> {
        let process = self.0.existing(account);
        future_into_py(py, async move {
            output(
                async {
                    let reply: Assets = process?.call("GetAssets", Empty {}, DEFAULT).await?;
                    value(&reply.assets_json)
                }
                .await,
            )
        })
    }
}
