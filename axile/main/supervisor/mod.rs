//! 同一账户的创建、恢复和停止共用一把锁。只有 API 边界依赖 Python。
mod api;
pub(crate) mod catalog;
mod process;
mod proxy;
mod quota;
mod rpc;
#[path = "../server/mod.rs"]
mod server;
mod streams;

use crate::pb as proto;

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use pyo3::prelude::*;
use serde_json::json;
use tokio::sync::{watch, Mutex as AsyncMutex};
use tokio::task::{AbortHandle, JoinHandle, JoinSet};
use tokio::time::sleep;
use tonic::{Code, Status};

pub(crate) use process::Hello;
use process::{Options, Process};
use streams::{Events, Watch};

type Result<T> = std::result::Result<T, Status>;

fn internal(error: impl std::fmt::Display) -> Status {
    Status::internal(error.to_string())
}

// 主管记录的是主机观察到的进程退出、采样时间，交易时钟由账户进程持有。
fn observation() -> (i64, String) {
    let us = now_us();
    (us / 1000, axile_storage::utc_observation(us).unwrap())
}

fn now_us() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_micros() as i64
}

#[derive(Default)]
struct Slot {
    gate: Arc<AsyncMutex<()>>,
    active: Mutex<Option<Arc<Process>>>,
    retry: Mutex<Option<AbortHandle>>,
    watch: Arc<Watch>,
}

impl Slot {
    fn resident(&self) -> Option<Arc<Process>> {
        self.active.lock().unwrap().clone()
    }

    fn current(&self) -> Option<Arc<Process>> {
        self.resident().filter(|p| p.alive() && !p.stopping())
    }

    fn cancel_retry(&self) {
        if let Some(retry) = self.retry.lock().unwrap().take() {
            retry.abort();
        }
    }
}

struct Manager {
    options: Options,
    slots: Mutex<BTreeMap<i64, Arc<Slot>>>,
    closed: AtomicBool,
    events: Events,
    quota: quota::Monitor,
    catalog_timeout: Duration,
    directory: watch::Sender<()>,
    sampling: Mutex<Option<JoinHandle<()>>>,
}

impl Manager {
    fn slot(&self, id: i64) -> Arc<Slot> {
        self.slots.lock().unwrap().entry(id).or_default().clone()
    }

    fn open(&self) -> bool {
        !self.closed.load(Ordering::Acquire)
    }

    fn current(&self, id: i64) -> Option<Arc<Process>> {
        if !self.open() {
            return None;
        }
        self.slots.lock().unwrap().get(&id)?.current()
    }

    fn running(&self) -> BTreeMap<i64, Arc<Process>> {
        self.slots
            .lock()
            .unwrap()
            .iter()
            .filter_map(|(&id, slot)| Some((id, slot.current()?)))
            .collect()
    }

    fn listen(self: &Arc<Self>) -> std::io::Result<()> {
        let weak = Arc::downgrade(self);
        axile_storage::listen_database(&self.options.database, move |changes| {
            let Some(owner) = weak.upgrade() else { return };
            for (id, source) in changes {
                if source == "account" {
                    owner.directory.send_replace(());
                    continue;
                }
                if matches!(
                    source,
                    "account_analysis"
                        | "account_cash_flow"
                        | "execution_event"
                        | "account_asset_snapshot"
                        | "target_weight_snapshot"
                        | "executerecord"
                ) {
                    if let Some(slot) = owner.slots.lock().unwrap().get(&id) {
                        slot.watch.invalidate(source.to_owned());
                    }
                }
                owner.events.send(id, source);
            }
        })?;
        let manager = self.clone();
        *self.sampling.lock().unwrap() =
            Some(pyo3_async_runtimes::tokio::get_runtime().spawn(async move {
                manager.quota.run(&manager).await;
            }));
        Ok(())
    }

    async fn retire(&self, slot: &Slot, old: Arc<Process>) -> Result<()> {
        let code = old.wait().await;
        let pid = old.pid;
        let path = self.options.database.clone();
        tokio::task::spawn_blocking(move || {
            let (ms, now) = observation();
            let id = &old.identity;
            let _lock=axile_storage::lock_account(std::path::Path::new(&path),id.account_id)
                .map_err(|e|axile_storage::error::AnalysisError::caused_by("ACCOUNT_CONFLICT",e))?;
            old.mirror.recover(&path, ms, &now)?;
            axile_storage::recover_interrupted(&path, &json!({"account_id":id.account_id,"created_at":now}))?;
            let failure = (code != 0).then(|| {
                let op=crate::runtime::trace::Operation::start(id.account_id,"worker");
                op.run(||{
// @trace 账户进程异常退出，退出码 {code}
trace!(code)
});
                json!({"observed_at":now,"run_id":op.id(),"message":"账户进程异常退出","error":{"exit_code":code}})
            });
            axile_storage::connection_end(&path, &json!({
                "binding":{"account_id":id.account_id,"config_key":id.config_key,"instance_id":id.instance_id},
                "last_failure":failure
            }))
        }).await.map_err(internal)?.map_err(internal)?;
        slot.active.lock().unwrap().take();
        self.events.send(pid.into(), "trace");
        self.quota.changed.notify_one();
        Ok(())
    }

    async fn resolve(self: &Arc<Self>, id: i64, wait: bool) -> Result<Arc<Process>> {
        if id <= 0 {
            return Err(Status::not_found("账户不存在"));
        }
        if let Some(current) = self.current(id) {
            return Ok(current);
        }
        let slot = self.slot(id);
        let gate = slot.gate.clone();
        let guard = if wait {
            gate.lock_owned().await
        } else {
            gate.try_lock_owned()
                .map_err(|_| Status::aborted("账户进程正在启动或切换"))?
        };
        let owner = self.clone();
        transaction(async move {
            let _guard = guard;
            owner.start(id, &slot, None).await
        })
        .await
    }

    async fn start(
        self: &Arc<Self>,
        id: i64,
        slot: &Arc<Slot>,
        prepared: Option<tokio::process::Child>,
    ) -> Result<Arc<Process>> {
        if !self.open() {
            return Err(Status::unavailable("账户主管已关闭"));
        }
        if let Some(current) = slot.current() {
            return Ok(current);
        }
        if let Some(old) = slot.resident() {
            self.retire(slot, old).await?;
        }
        let (process, child) = self.options.launch(id, prepared).await?;
        slot.cancel_retry();
        *slot.active.lock().unwrap() = Some(process.clone());
        self.monitor(id, slot.clone(), process.clone(), child);
        self.quota.changed.notify_one();
        if !self.open() {
            return Err(Status::unavailable("账户主管已关闭"));
        }
        Ok(process)
    }

    fn monitor(
        self: &Arc<Self>,
        id: i64,
        slot: Arc<Slot>,
        process: Arc<Process>,
        child: tokio::process::Child,
    ) {
        let owner = self.clone();
        tokio::spawn(async move {
            process.run(child, &owner, &slot).await;
            let _gate = slot.gate.lock().await;
            if !slot.resident().is_some_and(|p| Arc::ptr_eq(&p, &process)) {
                return;
            }
            let restart = !owner.options.diagnostic && !process.stopping();
            if let Err(err) = owner.retire(&slot, process).await {
                owner.events.failed(id, err);
            }
            if restart {
                owner.retry(id, &slot, 1);
            }
        });
    }

    fn retry(self: &Arc<Self>, id: i64, slot: &Arc<Slot>, seconds: u64) {
        if !self.open() {
            return;
        }
        let owner = self.clone();
        let pending = slot.clone();
        slot.cancel_retry();
        let retry = tokio::spawn(async move {
            sleep(Duration::from_secs(seconds)).await;
            let _gate = pending.gate.lock().await;
            pending.retry.lock().unwrap().take();
            owner.ensure(id, &pending, None).await;
        });
        *slot.retry.lock().unwrap() = Some(retry.abort_handle());
    }

    async fn ensure(
        self: &Arc<Self>,
        id: i64,
        slot: &Arc<Slot>,
        prepared: Option<tokio::process::Child>,
    ) {
        if let Err(err) = self.start(id, slot, prepared).await {
            if self.open() && err.code() != Code::NotFound {
                self.events.failed(id, err);
                self.retry(id, slot, 5);
            }
        }
    }

    async fn resident_ids(&self) -> Result<Vec<i64>> {
        let path = self.options.database.clone();
        let rows = tokio::task::spawn_blocking(move || {
            axile_storage::resident_accounts(&path, &json!({}))
        })
        .await
        .map_err(internal)?
        .map_err(internal)?;
        serde_json::from_value(rows).map_err(internal)
    }

    async fn restore(self: Arc<Self>) -> Result<()> {
        let mut tasks = JoinSet::new();
        for id in self.resident_ids().await? {
            let owner = self.clone();
            tasks.spawn(async move {
                let slot = owner.slot(id);
                let _gate = slot.gate.lock().await;
                owner.ensure(id, &slot, None).await;
            });
        }
        while let Some(result) = tasks.join_next().await {
            result.map_err(internal)?;
        }
        Ok(())
    }

    async fn stop(&self, slot: &Slot, retired: bool) -> Result<()> {
        slot.cancel_retry();
        let Some(old) = slot.resident() else {
            return Ok(());
        };
        if old.alive() && !old.stopping() {
            let shutdown = old
                .call::<proto::Empty>("Shutdown", proto::Empty {}, Some(Duration::from_secs(3)))
                .await;
            if let Err(status) = shutdown {
                if old.alive() && self.open() && !(retired && status.code() == Code::Aborted) {
                    return Err(status);
                }
            }
            old.stop.send_replace(Some(false));
        }
        self.retire(slot, old).await
    }

    async fn shutdown(self: Arc<Self>) -> Result<()> {
        self.closed.store(true, Ordering::Release);
        self.quota.changed.notify_one();
        let sampling = self.sampling.lock().unwrap().take();
        if let Some(sampling) = sampling {
            let _ = sampling.await;
        }
        let slots = self.slots.lock().unwrap().clone();
        let mut tasks = JoinSet::new();
        for slot in slots.into_values() {
            let owner = self.clone();
            tasks.spawn(async move {
                let _gate = slot.gate.lock().await;
                owner.stop(&slot, false).await
            });
        }
        let mut result = Ok(());
        while let Some(task) = tasks.join_next().await {
            result = result.and(task.unwrap_or_else(|e| Err(internal(e))));
        }
        axile_storage::unlisten_database();
        self.events.send(0, "closed");
        result
    }
}

// Python 调用方取消不能半途释放创建/回收锁。普通业务 RPC 仍随调用方取消。
async fn transaction<T: Send + 'static>(
    operation: impl Future<Output = Result<T>> + Send + 'static,
) -> Result<T> {
    tokio::spawn(operation).await.map_err(internal)?
}

pub(super) fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<api::AccountSupervisor>()?;
    m.add_class::<server::Server>()?;
    m.add_class::<server::Settings>()?;
    server::evidence::register(m)?;
    m.add_class::<server::trace::TraceSite>()?;
    m.add_class::<server::trace::TraceOperation>()?;
    m.add_function(pyo3::wrap_pyfunction!(server::trace::trace_build, m)?)?;
    m.add_function(pyo3::wrap_pyfunction!(server::trace::trace_collect, m)?)?;
    m.add_function(pyo3::wrap_pyfunction!(server::trace::trace_stats, m)?)?;
    m.add_function(pyo3::wrap_pyfunction!(server::trace::trace_warmup, m)?)?;
    m.add("CatalogError", m.py().get_type::<catalog::CatalogError>())?;
    m.add("RpcError", m.py().get_type::<rpc::RpcError>())
}
