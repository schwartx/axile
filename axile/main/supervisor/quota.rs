//! 额度变化触发合并采样。仅有订阅者且确实排队时更新等待时长。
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
            let ticking = self.latest.receiver_count() > 0
                && self.latest.borrow().as_ref().is_some_and(|p| p.waiting);
            tokio::select! {
                _ = self.changed.notified() => {}
                _ = tokio::time::sleep(Duration::from_millis(500)), if ticking => {}
            }
        }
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
        let waiting = display && sources.values().any(|s| s.current_waiting().1 > 0);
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
        // 观察者可能在请求入队后才订阅，不能等到下一次扣额才开始计时。
        if rx.borrow().as_ref().is_some_and(|p| p.waiting) {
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
