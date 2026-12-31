//! 每个 WebSocket 的请求号、取消及回包均在这里管理。慢连接每个订阅仅保留最新帧。
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use prost::{bytes::Bytes, Message};
use tokio::sync::Notify;
use tokio::task::AbortHandle;
use tokio::time::sleep;
use tonic::{Code, Status};

use super::proto::{AccountList, RuntimeAccess, RuntimeFrame};
use super::{internal, Manager, Result};
use crate::runtime::trace::Operation;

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
    fn send(&self, payload: Option<Bytes>, code: Code, done: bool) {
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
            run_id: Operation::current().map(|op| op.id().to_owned()),
            ..Default::default()
        };
        if pending.frame.replace((frame, done)).is_none() {
            routes.ready.push_back(self.key);
            queue.changed.notify_one();
        }
    }

    async fn route(&self, owner: Arc<Manager>, method: &str, data: Bytes) -> Result<()> {
        let id = self.key.0;
        if id == 0 {
            return self.accounts(&owner).await;
        }
        let access = crate::pb::runtime_access(method);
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
        let result = process.unary(&path, data, true, None).await?;
        if !owner.current(id).is_some_and(|p| Arc::ptr_eq(&p, &process)) {
            return Err(Status::unavailable("账户进程已切换"));
        }
        self.send(Some(result), Code::Ok, true);
        Ok(())
    }

    async fn watch(&self, owner: &Manager, data: Bytes) -> Result<()> {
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
                    use crate::pb::{watch_request::Topic, WatchRequest};
                    let topic = WatchRequest::decode(data.clone()).ok().map(|r| r.topic());
                    let fallback = if matches!(
                        topic,
                        Some(Topic::ConditionalSummary | Topic::ConditionalDetail)
                    ) {
                        let path = owner.options.database.clone();
                        let id = self.key.0;
                        tokio::task::spawn_blocking(move || {
                            crate::runtime::conditional::offline(
                                &path,
                                id,
                                topic == Some(Topic::ConditionalDetail),
                            )
                        })
                        .await
                        .map_err(internal)?
                        .ok()
                        .map(|row| row.encode_to_vec().into())
                    } else {
                        None
                    };
                    self.send(fallback, Code::Ok, false);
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
                self.send(Some(frame.encode_to_vec().into()), Code::Ok, false);
                previous = Some(frame);
            }
            changes.changed().await.map_err(internal)?;
        }
    }
}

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

    pub fn receive(&self, data: Bytes) -> Option<u16> {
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
        let reply = Reply {
            queue: Arc::downgrade(&self.queue),
            key,
        };
        let owner = self.owner.clone();
        let task = tokio::spawn(async move {
            // Never adopt a client-provided id. A socket can reuse request_id
            // after cancellation without inheriting any earlier operation.
            let call = async {
                if let Err(status) = reply.route(owner, &frame.method, payload).await {
                    if Operation::current().is_some() {
                        trace!(code = status.code());
                    }
                    reply.send(None, status.code(), true);
                }
            };
            if let Some(kind) = Operation::method(&frame.method) {
                Operation::start(key.0, kind).scope(call).await
            } else {
                call.await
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

    pub async fn next(&self) -> Vec<u8> {
        loop {
            if let Some(frame) = self.queue.pop() {
                return frame.encode_to_vec();
            }
            self.queue.changed.notified().await;
        }
    }
}
