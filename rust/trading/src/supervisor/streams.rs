//! 额度 ACK 不调用 Python。Watch 每个账户实例只开一条流，每位订阅者只留最新帧。
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axile_storage::QuotaMirror;
use prost::{bytes::Bytes, Message};
use pyo3::prelude::*;
use pyo3_async_runtimes::tokio::future_into_py;
use tokio::sync::{mpsc, watch, Notify};
use tokio::time::sleep;
use tokio_stream::wrappers::ReceiverStream;
use tonic::{Status, Streaming};

use super::proto::{QuotaPacket, RuntimeFrame};
use super::rpc::{error, Client};

#[derive(Default)]
pub(super) struct Events {
    pending: Mutex<HashSet<String>>,
    changed: Notify,
}

impl Events {
    fn send(&self, source: String) {
        if self.pending.lock().unwrap().insert(source) {
            self.changed.notify_one();
        }
    }

    pub async fn read(&self) -> Vec<String> {
        self.changed.notified().await;
        self.pending.lock().unwrap().drain().collect()
    }
}

pub(super) async fn mirror(client: &Client, book: &QuotaMirror, events: &Events) {
    loop {
        let (tx, rx) = mpsc::channel(1);
        let stream = client
            .stream(
                "/axile.account.v1.AccountService/MirrorQuota",
                ReceiverStream::new(rx),
                false,
            )
            .await;
        if let Ok(mut stream) = stream {
            while let Ok(Some(data)) = stream.message().await {
                let Ok(mut packet) = QuotaPacket::decode(data) else {
                    break;
                };
                if book.accept(&packet.identity, &packet.payload).is_err() {
                    break;
                }
                packet.payload.clear();
                if tx.send(packet.encode_to_vec().into()).await.is_err() {
                    break;
                }
                events.send("quota".into());
            }
        }
        events.send("quota_disconnected".into());
        sleep(Duration::from_millis(200)).await;
    }
}

#[derive(Default)]
struct Routes {
    next: u32,
    subscriptions: HashMap<u32, (Vec<u8>, watch::Sender<Option<RuntimeFrame>>)>,
    pending: HashSet<String>,
}

#[derive(Default)]
pub(super) struct Watch {
    routes: Mutex<Routes>,
    changed: Notify,
}

impl Watch {
    pub fn subscribe(self: &Arc<Self>, payload: Vec<u8>) -> Subscription {
        let (tx, rx) = watch::channel(None);
        let mut routes = self.routes.lock().unwrap();
        let id = loop {
            routes.next = routes.next.wrapping_add(1);
            if routes.next != 0 && !routes.subscriptions.contains_key(&routes.next) {
                break routes.next;
            }
        };
        routes.subscriptions.insert(id, (payload, tx));
        self.changed.notify_one();
        Subscription {
            watch: self.clone(),
            id,
            rx: Arc::new(tokio::sync::Mutex::new(rx)),
        }
    }

    pub fn invalidate(&self, source: String) {
        if self.routes.lock().unwrap().pending.insert(source) {
            self.changed.notify_one();
        }
    }

    fn diff(&self, sent: &mut HashSet<u32>) -> Vec<RuntimeFrame> {
        let mut routes = self.routes.lock().unwrap();
        let mut frames: Vec<_> = routes
            .pending
            .drain()
            .map(|method| RuntimeFrame {
                method,
                ..Default::default()
            })
            .collect();
        sent.retain(|&request_id| {
            let keep = routes.subscriptions.contains_key(&request_id);
            if !keep {
                frames.push(RuntimeFrame {
                    request_id,
                    ..Default::default()
                });
            }
            keep
        });
        for (&request_id, (payload, _)) in &routes.subscriptions {
            if sent.insert(request_id) {
                frames.push(RuntimeFrame {
                    request_id,
                    payload: Some(payload.clone()),
                    ..Default::default()
                });
            }
        }
        frames
    }

    async fn run_once(self: &Arc<Self>, client: &Client, events: &Events) -> Result<(), Status> {
        let routes = self.clone();
        let requests = async_stream::stream! {
            yield RuntimeFrame { method: "ready".into(), ..Default::default() }.encode_to_vec().into();
            let mut sent = HashSet::new();
            loop {
                for frame in routes.diff(&mut sent) {
                    yield frame.encode_to_vec().into();
                }
                routes.changed.notified().await;
            }
        };
        let mut stream = client
            .stream("/axile.account.v1.AccountService/Watch", requests, true)
            .await?;
        while let Some(data) = stream.message().await? {
            let frame = RuntimeFrame::decode(data).map_err(|_| Status::internal("无效账户帧"))?;
            if frame.request_id == 0 {
                events.send(frame.method);
            } else if let Some((_, tx)) = self
                .routes
                .lock()
                .unwrap()
                .subscriptions
                .get(&frame.request_id)
            {
                tx.send_replace(Some(frame));
            }
        }
        Ok(())
    }

    pub async fn run(self: &Arc<Self>, client: &Client, events: &Events) {
        loop {
            let _ = self.run_once(client, events).await;
            self.clear();
            sleep(Duration::from_millis(200)).await;
        }
    }

    pub fn clear(&self) {
        self.routes.lock().unwrap().subscriptions.clear();
    }
}

#[pyclass(frozen)]
pub(super) struct Subscription {
    watch: Arc<Watch>,
    id: u32,
    rx: Arc<tokio::sync::Mutex<watch::Receiver<Option<RuntimeFrame>>>>,
}

#[pymethods]
impl Subscription {
    fn next<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let rx = self.rx.clone();
        future_into_py(py, async move {
            let mut rx = rx.lock().await;
            if rx.changed().await.is_err() || rx.has_changed().is_err() {
                return Ok(None);
            }
            let frame = rx
                .borrow_and_update()
                .as_ref()
                .map(|f| (f.status, f.payload.clone()));
            Ok(frame)
        })
    }

    pub(super) fn close(&self) {
        self.watch
            .routes
            .lock()
            .unwrap()
            .subscriptions
            .remove(&self.id);
        self.watch.changed.notify_one();
    }
}

// 目录是一问一答，只有当前连接可以交付该请求的应答。
#[pyclass(frozen)]
pub(super) struct Catalog {
    replies: mpsc::Sender<Bytes>,
    demands: Arc<tokio::sync::Mutex<Streaming<Bytes>>>,
}

impl Catalog {
    pub async fn open(client: Client) -> PyResult<Self> {
        let (tx, rx) = mpsc::channel(1);
        let demands = client
            .stream(
                "/axile.account.v1.AccountService/ShareCatalog",
                ReceiverStream::new(rx),
                false,
            )
            .await
            .map_err(error)?;
        Ok(Self {
            replies: tx,
            demands: Arc::new(tokio::sync::Mutex::new(demands)),
        })
    }
}

#[pymethods]
impl Catalog {
    fn exchange<'py>(
        &self,
        py: Python<'py>,
        reply: Option<Vec<u8>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let tx = self.replies.clone();
        let rx = self.demands.clone();
        future_into_py(py, async move {
            if let Some(bytes) = reply {
                tx.send(bytes.into())
                    .await
                    .map_err(|_| error(Status::unavailable("目录流中断")))?;
            }
            let packet = rx.lock().await.message().await.map_err(error)?;
            Ok(packet.map(|v| v.to_vec()))
        })
    }
}
