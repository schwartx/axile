//! 额度变化触发合并采样。有订阅者查看等待队列时，额外刷新已等待和预计剩余时间。
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axile_storage::{QuotaMonitor, QuotaSample};
use tokio::sync::{watch, Mutex as AsyncMutex, Notify};
use tokio::task::JoinSet;

use super::proto::{Quota, QuotaRequest};
use super::{internal, observation, Manager, Result};

struct Published {
    version: u64,
    waiting: bool,
    snapshot: Arc<str>,
    update: Option<Arc<str>>,
}

pub(super) struct Monitor {
    pub changed: Notify,
    gate: AsyncMutex<()>,
    state: Arc<Mutex<QuotaMonitor>>,
    latest: watch::Sender<Option<Arc<Published>>>,
}

impl Monitor {
    pub fn new() -> Self {
        Self {
            changed: Notify::new(),
            gate: AsyncMutex::new(()),
            state: Arc::new(Mutex::new(QuotaMonitor::new())),
            latest: watch::Sender::new(None),
        }
    }

    pub async fn run(&self, owner: &Manager) {
        while owner.open() {
            if let Err(error) = self.refresh(owner, None).await {
                owner.events.failed(0, format!("额度监控采样失败: {error}"));
            }
            if self.tracking_queue() {
                // 所有订阅者共用一次采样。放行、终止等事件仍立即唤醒监控。
                tokio::select! {
                    _ = self.changed.notified() => continue,
                    _ = tokio::time::sleep(Duration::from_secs(1)) => continue,
                    _ = self.latest.closed() => {}
                }
            }
            self.changed.notified().await;
        }
    }

    fn tracking_queue(&self) -> bool {
        self.latest.receiver_count() > 0
            && self
                .latest
                .borrow()
                .as_ref()
                .is_some_and(|frame| frame.waiting)
    }

    pub async fn refresh(&self, owner: &Manager, account: Option<i64>) -> Result<Option<Vec<u8>>> {
        let _guard = self.gate.lock().await;
        let display = account.is_some() || self.latest.receiver_count() > 0;
        let mut tasks = JoinSet::new();
        for (id, process) in owner.running() {
            tasks.spawn(async move {
                let result = process
                    .call::<Quota>(
                        "GetQuota",
                        QuotaRequest { display },
                        Some(Duration::from_millis(500)),
                    )
                    .await;
                (id, process, result)
            });
        }
        let mut sources = BTreeMap::new();
        let mut mirrors = BTreeMap::new();
        while let Some(result) = tasks.join_next().await {
            let (id, process, sample) = result.map_err(internal)?;
            if process.alive() {
                mirrors.insert(id, process.mirror.clone());
            }
            if let Ok(sample) = sample {
                sources.insert(
                    id,
                    QuotaSample {
                        snapshot: sample.snapshot,
                        account_waiting: sample.account_waiting,
                        account_waiting_total: sample.account_waiting_total,
                        sampled_at_ms: sample.sampled_at_ms,
                        stale: !process.alive(),
                    },
                );
            }
        }
        // 已结束会话会保留最后一帧，不能用其历史队列启动定时采样。
        let waiting = sources.values().any(|s| {
            !s.stale
                && (s.account_waiting_total > 0
                    || s.snapshot
                        .as_ref()
                        .is_some_and(|f| f.committed.is_none() && f.waiting_total > 0))
        });
        let path = owner.options.database.clone();
        let state = self.state.clone();
        let frames = tokio::task::spawn_blocking(move || {
            let (now, created) = observation();
            state
                .lock()
                .unwrap()
                .refresh(&path, sources, now, created, display, mirrors, account)
        })
        .await
        .map_err(internal)?
        .map_err(internal)?;
        if let Some(error) = frames.warning_error {
            owner.events.failed(0, format!("额度预警入队失败: {error}"));
        }
        for id in frames.pending {
            owner.events.send(id, "notification_event");
        }
        if let Some(snapshot) = frames.snapshot {
            self.latest.send_replace(Some(Arc::new(Published {
                version: frames.version,
                waiting,
                snapshot: String::from_utf8(snapshot).map_err(internal)?.into(),
                update: frames
                    .update
                    .map(String::from_utf8)
                    .transpose()
                    .map_err(internal)?
                    .map(Into::into),
            })));
        }
        Ok(frames.account)
    }

    pub async fn subscribe(&self, owner: &Manager) -> Result<Feed> {
        let rx = self.latest.subscribe();
        self.refresh(owner, None).await?;
        // 首位订阅者可能在请求排队后才接入，此前监控只等待额度变化。
        if self.tracking_queue() {
            self.changed.notify_one();
        }
        Ok(Feed { rx, last: None })
    }
}

pub(super) struct Feed {
    rx: watch::Receiver<Option<Arc<Published>>>,
    last: Option<u64>,
}

impl Feed {
    pub async fn next(&mut self) -> Option<(&'static str, Arc<str>)> {
        while self.rx.changed().await.is_ok() {
            let current = self.rx.borrow_and_update().clone()?;
            if self.last == Some(current.version) {
                continue;
            }
            let previous = self.last.replace(current.version);
            if previous.is_some_and(|v| v + 1 == current.version) {
                if let Some(update) = &current.update {
                    return Some(("update", update.clone()));
                }
            }
            return Some(("snapshot", current.snapshot.clone()));
        }
        None
    }
}
