//! Watch 每个账户实例只开一条流，每位订阅者只留最新帧。
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use prost::{bytes::Bytes, Message};
use tokio::sync::{mpsc, watch, Notify};
use tokio::time::sleep;
use tokio_stream::wrappers::ReceiverStream;
use tonic::Status;

use super::proto::{QuotaPacket, RuntimeFrame};
use super::{Manager, Process};

#[derive(Default)]
pub(super) struct Events {
    pending: Mutex<HashSet<(i64, String, String)>>,
    changed: Notify,
}

impl Events {
    pub fn send(&self, id: i64, source: &str) {
        self.push((id, source.to_owned(), String::new()));
    }

    pub fn failed(&self, id: i64, error: impl std::fmt::Display) {
        self.push((id, "error".into(), error.to_string()));
    }

    fn push(&self, event: (i64, String, String)) {
        if self.pending.lock().unwrap().insert(event) {
            self.changed.notify_one();
        }
    }

    pub async fn read(&self) -> Vec<(i64, String, String)> {
        self.changed.notified().await;
        self.pending.lock().unwrap().drain().collect()
    }
}

pub(super) async fn mirror(process: &Process, owner: &Manager) {
    loop {
        if let Ok(mut stream) = process.client.mirror_quota().await {
            while let Ok(Some(data)) = stream.message().await {
                let Ok(packet) = QuotaPacket::decode(data) else {
                    break;
                };
                let Some(state) = packet.state else { break };
                if packet.instance_id != process.identity.instance_id
                    || process.mirror.accept(state).is_err()
                {
                    break;
                }
                owner.quota.changed.notify_one();
            }
        }
        if owner.open() && !process.stopping() {
            owner
                .events
                .send(process.identity.account_id, "quota_disconnected");
        }
        sleep(Duration::from_millis(200)).await;
    }
}

#[derive(Default)]
struct Routes {
    connected: bool,
    next: u32,
    subscriptions: HashMap<u32, (Bytes, watch::Sender<Option<RuntimeFrame>>)>,
    pending: HashSet<String>,
}

#[derive(Default)]
pub(super) struct Watch {
    routes: Mutex<Routes>,
    changed: Notify,
}

impl Watch {
    pub fn subscribe(self: &Arc<Self>, payload: Bytes) -> Subscription {
        let (tx, mut rx) = watch::channel(None);
        let mut routes = self.routes.lock().unwrap();
        let id = loop {
            routes.next = routes.next.wrapping_add(1);
            if routes.next != 0 && !routes.subscriptions.contains_key(&routes.next) {
                break routes.next;
            }
        };
        if !routes.connected {
            rx.mark_changed();
        }
        routes.subscriptions.insert(id, (payload, tx));
        self.changed.notify_one();
        Subscription {
            watch: self.clone(),
            id,
            rx,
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

    async fn run_once(self: &Arc<Self>, process: &Process, events: &Events) -> Result<(), Status> {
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
        let mut stream = process
            .client
            .stream("/axile.account.v1.AccountService/Watch", requests, true)
            .await?;
        self.routes.lock().unwrap().connected = true;
        while let Some(data) = stream.message().await? {
            let frame = RuntimeFrame::decode(data).map_err(|_| Status::internal("无效账户帧"))?;
            if frame.request_id == 0 {
                events.send(process.identity.account_id, &frame.method);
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

    pub async fn run(self: &Arc<Self>, process: &Process, events: &Events) {
        loop {
            let _ = self.run_once(process, events).await;
            self.disconnect();
            sleep(Duration::from_millis(200)).await;
        }
    }

    pub fn disconnect(&self) {
        let mut routes = self.routes.lock().unwrap();
        routes.connected = false;
        for (_, tx) in routes.subscriptions.values() {
            tx.send_replace(None);
        }
    }
}

pub(super) struct Subscription {
    watch: Arc<Watch>,
    id: u32,
    pub rx: watch::Receiver<Option<RuntimeFrame>>,
}

impl Drop for Subscription {
    fn drop(&mut self) {
        self.watch
            .routes
            .lock()
            .unwrap()
            .subscriptions
            .remove(&self.id);
        self.watch.changed.notify_one();
    }
}

pub(super) async fn signal_parameters(process: &Process, owner: &Manager) {
    use super::proto::{SignalParameterRequest, SignalParameters, Symbols};
    loop {
        let (tx, rx) = mpsc::channel(1);
        let stream = process
            .client
            .stream(
                "/axile.account.v1.AccountService/QuerySignalParameters",
                ReceiverStream::new(rx),
                false,
            )
            .await;
        if let Ok(mut stream) = stream {
            while let Ok(Some(data)) = stream.message().await {
                let Ok(request) = SignalParameterRequest::decode(data) else {
                    break;
                };
                let peer = owner
                    .current(request.account_id)
                    .filter(|p| p.identity.account_id != process.identity.account_id);
                let result = match peer {
                    Some(peer) => {
                        use crate::runtime::trace::Operation;
                        // One operation crosses accounts. Each side is indexed
                        // under its own account and queried independently.
                        let call = peer.call(
                            "GetSignalParameters",
                            Symbols {
                                symbols: request.symbols,
                            },
                            Some(Duration::from_secs(60)),
                        );
                        match request
                            .run_id
                            .filter(|id| uuid::Uuid::parse_str(id).is_ok())
                        {
                            Some(run) => {
                                Operation::new(request.account_id, run, "market")
                                    .scope(call)
                                    .await
                            }
                            None => call.await,
                        }
                    }
                    None => Err(Status::unavailable("合约参数来源账户不可用")),
                };
                let reply = result.unwrap_or_else(|e| SignalParameters {
                    error: e.message().into(),
                    ..Default::default()
                });
                if tx.send(reply.encode_to_vec().into()).await.is_err() {
                    break;
                }
            }
        }
        sleep(Duration::from_millis(500)).await;
    }
}
