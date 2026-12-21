//! 同一账户的生命周期串行，进程退出并完成额度恢复后才允许创建下一代。
mod process;
mod rpc;
mod streams;

#[allow(dead_code)]
mod proto {
    include!(concat!(env!("OUT_DIR"), "/axile.account.v1.rs"));
}

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use pyo3::exceptions::{PyLookupError, PyRuntimeError};
use pyo3::prelude::*;
use pyo3_async_runtimes::{into_future_with_locals, tokio::future_into_py, TaskLocals};
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};
use tokio::task::{AbortHandle, JoinSet};
use tokio::time::sleep;
use tonic::Code;

use process::{AccountChannel, Options, Process};

pyo3::import_exception!(axile.server.account_runtime.transport, Busy);

struct Resident {
    process: Arc<Process>,
    view: Py<PyAny>,
}

impl Resident {
    fn view(&self) -> Py<PyAny> {
        Python::attach(|py| self.view.clone_ref(py))
    }
}

#[derive(Default)]
struct Slot {
    gate: Arc<AsyncMutex<()>>,
    active: Mutex<Option<Arc<Resident>>>,
    retry: Mutex<Option<AbortHandle>>,
}

impl Slot {
    fn resident(&self) -> Option<Arc<Resident>> {
        self.active.lock().unwrap().clone()
    }

    fn current(&self) -> Option<Arc<Resident>> {
        self.resident()
            .filter(|r| r.process.alive() && !r.process.stopping())
    }

    fn cancel_retry(&self) {
        if let Some(retry) = self.retry.lock().unwrap().take() {
            retry.abort();
        }
    }
}

#[pyclass]
struct Lease(Option<OwnedMutexGuard<()>>);

#[pymethods]
impl Lease {
    fn release(&mut self) {
        self.0.take();
    }
}

#[derive(Default)]
#[pyclass(frozen, subclass)]
struct AccountSupervisor {
    slots: Mutex<BTreeMap<i64, Arc<Slot>>>,
    closed: AtomicBool,
}

impl AccountSupervisor {
    fn slot(&self, id: i64) -> Arc<Slot> {
        self.slots.lock().unwrap().entry(id).or_default().clone()
    }

    fn open(&self) -> bool {
        !self.closed.load(Ordering::Acquire)
    }
}

struct Context {
    owner: Py<AccountSupervisor>,
    locals: TaskLocals,
}

impl Context {
    fn new(py: Python<'_>, owner: Py<AccountSupervisor>) -> PyResult<Arc<Self>> {
        Ok(Arc::new(Self {
            owner,
            locals: TaskLocals::with_running_loop(py)?,
        }))
    }

    fn notify(&self) {
        Python::attach(|py| {
            let result = self.owner.bind(py).getattr("_notify").and_then(|notify| {
                self.locals
                    .event_loop(py)
                    .call_method1("call_soon_threadsafe", (notify,))
            });
            if let Err(err) = result {
                err.write_unraisable(py, None);
            }
        });
    }

    fn failed(&self, id: i64, err: PyErr) {
        Python::attach(|py| {
            if let Err(e) = self.owner.call_method1(py, "_failed", (id, err)) {
                e.write_unraisable(py, None);
            }
        });
    }

    async fn retire(&self, slot: &Slot, old: &Resident) -> PyResult<()> {
        let code = old.process.wait().await;
        let finish = Python::attach(|py| {
            let hook = self
                .owner
                .bind(py)
                .call_method1("_reap", (old.view.bind(py), code))?;
            into_future_with_locals(&self.locals, hook)
        })?;
        finish.await?;
        slot.active.lock().unwrap().take();
        self.notify();
        Ok(())
    }

    async fn resolve(self: Arc<Self>, id: i64, wait: bool) -> PyResult<Arc<Resident>> {
        if id <= 0 {
            return Err(PyLookupError::new_err("账户不存在"));
        }
        let slot = self.owner.get().slot(id);
        if !self.owner.get().open() {
            return Err(PyRuntimeError::new_err("账户主管已关闭"));
        }
        if let Some(current) = slot.current() {
            return Ok(current);
        }
        let gate = slot.gate.clone();
        let guard = if wait {
            gate.lock_owned().await
        } else {
            gate.try_lock_owned()
                .map_err(|_| Busy::new_err("账户进程正在启动或切换"))?
        };
        transaction(async move {
            let _guard = guard;
            self.start(id, &slot).await
        })
        .await
    }

    async fn start(self: &Arc<Self>, id: i64, slot: &Arc<Slot>) -> PyResult<Arc<Resident>> {
        if let Some(current) = slot.current() {
            return Ok(current);
        }
        if let Some(old) = slot.resident() {
            self.retire(slot, &old).await?;
        }
        if !self.owner.get().open() {
            return Err(PyRuntimeError::new_err("账户主管已关闭"));
        }
        let options: Options =
            Python::attach(|py| self.owner.bind(py).call_method0("_options")?.extract())?;
        let (process, child) = options.launch(id).await?;
        let attach = Python::attach(|py| {
            let hook = self
                .owner
                .bind(py)
                .call_method1("_attach", (AccountChannel(process.clone()),))?;
            into_future_with_locals(&self.locals, hook)
        })?;
        let resident = Arc::new(Resident {
            process,
            view: attach.await?,
        });
        slot.cancel_retry();
        *slot.active.lock().unwrap() = Some(resident.clone());
        self.monitor(
            id,
            slot.clone(),
            resident.clone(),
            child,
            options.diagnostic,
        );
        self.notify();
        if !self.owner.get().open() {
            return Err(PyRuntimeError::new_err("账户主管已关闭"));
        }
        Ok(resident)
    }

    fn monitor(
        self: &Arc<Self>,
        id: i64,
        slot: Arc<Slot>,
        resident: Arc<Resident>,
        child: tokio::process::Child,
        diagnostic: bool,
    ) {
        let ctx = self.clone();
        tokio::spawn(async move {
            resident.process.run(child).await;
            let _gate = slot.gate.lock().await;
            if !slot.resident().is_some_and(|r| Arc::ptr_eq(&r, &resident)) {
                return;
            }
            if let Err(err) = ctx.retire(&slot, &resident).await {
                ctx.failed(id, err);
            }
            if !diagnostic && !resident.process.stopping() {
                ctx.retry(id, &slot, 1);
            }
        });
    }

    fn retry(self: &Arc<Self>, id: i64, slot: &Arc<Slot>, seconds: u64) {
        if !self.owner.get().open() {
            return;
        }
        let ctx = self.clone();
        let pending = slot.clone();
        slot.cancel_retry();
        let retry = tokio::spawn(async move {
            sleep(Duration::from_secs(seconds)).await;
            let _gate = pending.gate.lock().await;
            pending.retry.lock().unwrap().take();
            ctx.ensure(id, &pending).await;
        });
        *slot.retry.lock().unwrap() = Some(retry.abort_handle());
    }

    async fn ensure(self: &Arc<Self>, id: i64, slot: &Arc<Slot>) {
        if let Err(err) = self.start(id, slot).await {
            if self.owner.get().open()
                && !Python::attach(|py| err.is_instance_of::<PyLookupError>(py))
            {
                self.failed(id, err);
                self.retry(id, slot, 5);
            }
        }
    }

    async fn stop(&self, slot: &Slot, retired: bool) -> PyResult<()> {
        slot.cancel_retry();
        let Some(old) = slot.resident() else {
            return Ok(());
        };
        let process = &old.process;
        if process.alive() && !process.stopping() {
            let shutdown = process
                .client
                .unary(
                    "/axile.account.v1.AccountService/Shutdown",
                    Default::default(),
                    false,
                    Some(Duration::from_secs(3)),
                )
                .await;
            if let Err(status) = shutdown {
                if process.alive()
                    && self.owner.get().open()
                    && !(retired && status.code() == Code::Aborted)
                {
                    return Err(rpc::error(status));
                }
            }
            process.stop.send_replace(Some(false));
        }
        self.retire(slot, &old).await
    }
}

// 调用方取消不能半途释放创建/回收锁。普通业务 RPC 仍随调用方取消。
async fn transaction<T: Send + 'static>(
    operation: impl Future<Output = PyResult<T>> + Send + 'static,
) -> PyResult<T> {
    tokio::spawn(operation)
        .await
        .map_err(|err| PyRuntimeError::new_err(err.to_string()))?
}

#[pymethods]
impl AccountSupervisor {
    #[new]
    fn new() -> Self {
        Self::default()
    }

    #[getter]
    fn processes(&self) -> BTreeMap<i64, Py<PyAny>> {
        let slots = self.slots.lock().unwrap().clone();
        slots
            .into_iter()
            .filter_map(|(id, slot)| Some((id, slot.resident()?.view())))
            .collect()
    }

    fn current(&self, id: i64) -> Option<Py<PyAny>> {
        if !self.open() {
            return None;
        }
        let slot = self.slots.lock().unwrap().get(&id)?.clone();
        Some(slot.current()?.view())
    }

    fn _lock<'py>(&self, py: Python<'py>, id: i64) -> PyResult<Bound<'py, PyAny>> {
        let gate = self.slot(id).gate.clone();
        future_into_py(py, async move { Ok(Lease(Some(gate.lock_owned().await))) })
    }

    #[pyo3(signature = (id, *, wait=true))]
    fn get<'py>(
        slf: Py<Self>,
        py: Python<'py>,
        id: i64,
        wait: bool,
    ) -> PyResult<Bound<'py, PyAny>> {
        let ctx = Context::new(py, slf)?;
        future_into_py(py, async move { Ok(ctx.resolve(id, wait).await?.view()) })
    }

    fn forward<'py>(
        slf: Py<Self>,
        py: Python<'py>,
        id: i64,
        path: String,
        data: Vec<u8>,
        wait: bool,
    ) -> PyResult<Bound<'py, PyAny>> {
        let ctx = Context::new(py, slf)?;
        future_into_py(py, async move {
            let resident = ctx.clone().resolve(id, wait).await?;
            let process = &resident.process;
            // 切换前后的请求都不能把旧实例回执当作新会话的结果。
            let check = || {
                if ctx.owner.get().open() && process.alive() && !process.stopping() {
                    Ok(())
                } else {
                    Err(rpc::error(tonic::Status::unavailable("账户进程已切换")))
                }
            };
            check()?;
            let response = process.unary(&path, data, true, None).await?;
            check()?;
            Ok(response)
        })
    }

    fn ensure_resident<'py>(
        slf: Py<Self>,
        py: Python<'py>,
        id: i64,
    ) -> PyResult<Bound<'py, PyAny>> {
        let ctx = Context::new(py, slf)?;
        future_into_py(
            py,
            transaction(async move {
                let slot = ctx.owner.get().slot(id);
                let _gate = slot.gate.lock().await;
                ctx.ensure(id, &slot).await;
                Ok(())
            }),
        )
    }

    fn restart<'py>(
        slf: Py<Self>,
        py: Python<'py>,
        id: i64,
        instance_id: String,
    ) -> PyResult<Bound<'py, PyAny>> {
        let ctx = Context::new(py, slf)?;
        future_into_py(
            py,
            transaction(async move {
                let slot = ctx.owner.get().slot(id);
                let _gate = slot.gate.lock().await;
                let old = slot
                    .current()
                    .filter(|r| r.process.identity.instance_id == instance_id)
                    .ok_or_else(|| Busy::new_err("账户进程已切换，请刷新连接详情"))?;
                old.process.stop.send_replace(Some(true));
                ctx.start(id, &slot).await?;
                Ok(())
            }),
        )
    }

    #[pyo3(signature = (id, *, retired=false))]
    fn stop_locked<'py>(
        slf: Py<Self>,
        py: Python<'py>,
        id: i64,
        retired: bool,
    ) -> PyResult<Bound<'py, PyAny>> {
        let ctx = Context::new(py, slf)?;
        future_into_py(py, async move {
            ctx.stop(&ctx.owner.get().slot(id), retired).await
        })
    }

    fn shutdown<'py>(slf: Py<Self>, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let ctx = Context::new(py, slf)?;
        ctx.owner.get().closed.store(true, Ordering::Release);
        let slots = ctx.owner.get().slots.lock().unwrap().clone();
        future_into_py(
            py,
            transaction(async move {
                let mut tasks = JoinSet::new();
                for slot in slots.into_values() {
                    let ctx = ctx.clone();
                    tasks.spawn(async move {
                        let _gate = slot.gate.lock().await;
                        ctx.stop(&slot, false).await
                    });
                }
                let mut result = Ok(());
                while let Some(task) = tasks.join_next().await {
                    result = result
                        .and(task.unwrap_or_else(|e| Err(PyRuntimeError::new_err(e.to_string()))));
                }
                result
            }),
        )
    }
}

pub(super) fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<AccountSupervisor>()?;
    m.add("RpcError", m.py().get_type::<rpc::RpcError>())
}
