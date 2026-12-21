//! 每个 WebSocket 的请求号、取消及回包均在这里管理。慢连接每个订阅仅保留最新帧。
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use prost::Message;
use pyo3::prelude::*;
use pyo3_async_runtimes::tokio::{future_into_py, get_runtime};
use tokio::sync::Notify;
use tokio::task::AbortHandle;
use tokio::time::sleep;
use tonic::{Code, Status};

use super::proto::{AccountList, RuntimeAccess, RuntimeFrame};
use super::{internal, Manager, Result};

type Key = (i64, u32);

struct Pending {
    task: AbortHandle,
    frame: Option<(RuntimeFrame, bool)>,
}

impl Drop for Pending {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[derive(Default)]
struct Routes {
    pending: HashMap<Key, Pending>,
    ready: VecDeque<Key>,
}

#[derive(Default)]
struct Queue {
    routes: Mutex<Routes>,
    changed: Notify,
}

impl Queue {
    fn pop(&self) -> Option<RuntimeFrame> {
        let mut routes = self.routes.lock().unwrap();
        let key = routes.ready.pop_front()?;
        let (frame, done) = routes.pending.get_mut(&key)?.frame.take()?;
        if done {
            routes.pending.remove(&key);
        }
        Some(frame)
    }
}

struct Reply {
    queue: Weak<Queue>,
    key: Key,
}

impl Reply {
    fn send(&self, payload: Option<Vec<u8>>, code: Code, done: bool) {
        let Some(queue) = self.queue.upgrade() else {
            return;
        };
        let mut routes = queue.routes.lock().unwrap();
        let Some(pending) = routes.pending.get_mut(&self.key) else {
            return;
        };
        // 同一请求号取消后可立即复用，旧任务的迟到回复不能串到新请求。
        if pending.task.id() != tokio::task::id() {
            return;
        }
        let frame = RuntimeFrame {
            account_id: self.key.0,
            request_id: self.key.1,
            payload,
            status: code as u32,
            ..Default::default()
        };
        if pending.frame.replace((frame, done)).is_none() {
            routes.ready.push_back(self.key);
            queue.changed.notify_one();
        }
    }

    async fn route(&self, owner: Arc<Manager>, method: &str, data: Vec<u8>) -> Result<()> {
        let id = self.key.0;
        if id == 0 {
            return self.accounts(&owner).await;
        }
        let access = include!(concat!(env!("OUT_DIR"), "/runtime_access.rs"));
        if access == RuntimeAccess::Internal as i32 {
            return Err(Status::permission_denied("该操作仅限内部调用"));
        }
        let limit = if access == RuntimeAccess::ImmediateLarge as i32 {
            4 << 20
        } else {
            1024
        };
        if data.len() > limit {
            return Err(Status::resource_exhausted("请求超过限制"));
        }
        if method == "Watch" {
            return self.watch(&owner, data).await;
        }
        let process = owner
            .resolve(id, access == RuntimeAccess::Standard as i32)
            .await?;
        let path = format!("/axile.account.v1.AccountService/{method}");
        let result = process.unary(&path, data.into(), true, None).await?;
        if !owner.current(id).is_some_and(|p| Arc::ptr_eq(&p, &process)) {
            return Err(Status::unavailable("账户进程已切换"));
        }
        self.send(Some(result.to_vec()), Code::Ok, true);
        Ok(())
    }

    async fn watch(&self, owner: &Manager, data: Vec<u8>) -> Result<()> {
        let slot = owner.slot(self.key.0);
        let mut unavailable = false;
        loop {
            let mut sub = slot.watch.subscribe(data.clone());
            while sub.rx.changed().await.is_ok() {
                let frame = sub.rx.borrow_and_update().clone();
                let status = frame.as_ref().map_or(0, |f| f.status);
                if status != 0 && status != Code::Internal as u32 {
                    self.send(None, Code::from_i32(status as i32), true);
                    return Ok(());
                }
                if let Some(payload) = frame.and_then(|f| f.payload) {
                    self.send(Some(payload), Code::Ok, false);
                    unavailable = false;
                } else if !unavailable {
                    self.send(None, Code::Ok, false);
                    unavailable = true;
                }
                if status != 0 {
                    break;
                }
            }
            drop(sub);
            sleep(Duration::from_secs(1)).await;
        }
    }

    async fn accounts(&self, owner: &Manager) -> Result<()> {
        let mut changes = owner.directory.subscribe();
        let mut previous = None;
        loop {
            changes.borrow_and_update();
            let path = owner.options.database.clone();
            let rows = tokio::task::spawn_blocking(move || {
                axile_storage::account_directory(&path, &serde_json::Value::Null)
            })
            .await
            .map_err(internal)?;
            let rows = match rows {
                Ok(rows) => rows,
                Err(error) => {
                    owner.events.failed(0, error);
                    sleep(Duration::from_secs(1)).await;
                    continue;
                }
            };
            let frame: AccountList = serde_json::from_value(rows).map_err(internal)?;
            if previous.as_ref() != Some(&frame) {
                self.send(Some(frame.encode_to_vec()), Code::Ok, false);
                previous = Some(frame);
            }
            changes.changed().await.map_err(internal)?;
        }
    }
}

#[pyclass(frozen)]
pub(super) struct RuntimeSocket {
    owner: Arc<Manager>,
    queue: Arc<Queue>,
}

impl RuntimeSocket {
    pub fn new(owner: Arc<Manager>) -> Self {
        Self {
            owner,
            queue: Arc::default(),
        }
    }
}

#[pymethods]
impl RuntimeSocket {
    fn receive(&self, data: &[u8], validate_update: &Bound<'_, PyAny>) -> Option<u16> {
        if data.len() > (4 << 20) + 128 {
            return Some(1003);
        }
        let Ok(frame) = RuntimeFrame::decode(data) else {
            return Some(1007);
        };
        let key = (frame.account_id, frame.request_id);
        let local = key.0 == 0
            && (frame.payload.is_none()
                || (frame.method == "WatchAccounts" && frame.payload.as_ref().unwrap().is_empty()));
        if key.1 == 0 || (key.0 <= 0 && !local) {
            return Some(1008);
        }
        let mut routes = self.queue.routes.lock().unwrap();
        let Some(payload) = frame.payload else {
            if routes.pending.remove(&key).is_some() {
                routes.ready.retain(|k| *k != key);
            }
            return None;
        };
        if routes.pending.contains_key(&key) {
            return Some(1008);
        }
        // 仅表单需要 Python 校验，其他命令直接由原生路由转发。
        let validation = (frame.method == "UpdateConfig").then(|| {
            validate_update
                .call1((key.0, payload.as_slice()))
                .and_then(pyo3_async_runtimes::tokio::into_future)
        });
        let reply = Reply {
            queue: Arc::downgrade(&self.queue),
            key,
        };
        let owner = self.owner.clone();
        let task = get_runtime().spawn(async move {
            let payload = match validation {
                None => payload,
                Some(check) => {
                    let validated = async {
                        let value = check?.await?;
                        Python::attach(|py| value.extract::<Vec<u8>>(py))
                    }
                    .await;
                    match validated {
                        Ok(bytes) => bytes,
                        Err(error) => {
                            let code = Python::attach(|py| {
                                if error.is_instance_of::<pyo3::exceptions::PyLookupError>(py) {
                                    Code::NotFound
                                } else {
                                    Code::InvalidArgument
                                }
                            });
                            reply.send(None, code, true);
                            return;
                        }
                    }
                }
            };
            if let Err(status) = reply.route(owner, &frame.method, payload).await {
                reply.send(None, status.code(), true);
            }
        });
        routes.pending.insert(
            key,
            Pending {
                task: task.abort_handle(),
                frame: None,
            },
        );
        None
    }

    fn next<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let queue = self.queue.clone();
        future_into_py(py, async move {
            loop {
                if let Some(frame) = queue.pop() {
                    return Ok(frame.encode_to_vec());
                }
                queue.changed.notified().await;
            }
        })
    }

    fn close(&self) {
        let mut routes = self.queue.routes.lock().unwrap();
        routes.pending.clear();
        routes.ready.clear();
    }
}
