//! 同步 SDK 线程释放 GIL 等待确认。只有收到同一条消息的 ACK 才可放行。
pub(super) mod counters;
pub(super) mod session;
pub(super) mod risk;
pub(super) mod dispatch;
use super::Error;
use super::{pb::QuotaPacket, server::Replies};
use axile_storage::QuotaChannel;
use prost::Message;
use std::{sync::Arc, time::Duration};
use tokio::sync::{mpsc, oneshot, watch, Mutex};
use tonic::{Status, Streaming};

const TIMEOUT: Duration = Duration::from_secs(5);

struct Ticket {
    payload: Vec<u8>,
    ack: oneshot::Sender<()>,
}

#[derive(Clone)]
pub(crate) struct QuotaStream {
    worker: tokio::runtime::Handle,
    ready: watch::Sender<Option<mpsc::Sender<Ticket>>>,
    // 每次只有一个流可以写入。断线只重发尚未确认的事实，不保存交易指令。
    retry: Arc<Mutex<Option<Vec<u8>>>>,
}

struct Connection(QuotaStream);

impl Drop for Connection {
    fn drop(&mut self) {
        self.0.ready.send_replace(None);
    }
}

impl QuotaStream {
    pub(super) fn new() -> Self {
        Self {
            worker: tokio::runtime::Handle::current(),
            ready: watch::channel(None).0,
            retry: Arc::default(),
        }
    }

    async fn connected(&self) -> mpsc::Sender<Ticket> {
        self.ready
            .subscribe()
            .wait_for(Option::is_some)
            .await
            .unwrap()
            .as_ref()
            .unwrap()
            .clone()
    }

    pub(super) fn serve(
        &self,
        account: i64,
        instance: String,
        mut input: Streaming<Vec<u8>>,
    ) -> Result<Replies, Status> {
        let mut pending = self
            .retry
            .clone()
            .try_lock_owned()
            .map_err(|_| Status::already_exists("额度确认流已存在"))?;
        let connection = Connection(self.clone());
        let mut channel = QuotaChannel::new(account, instance);
        Ok(Box::pin(async_stream::try_stream! {
            let (tx, mut rx) = mpsc::channel::<Ticket>(1);
            let mut connect = Some(tx);
            loop {
                let ack = if pending.is_some() {
                    None
                } else {
                    if let Some(tx) = connect.take() {
                        connection.0.ready.send_replace(Some(tx));
                    }
                    let ticket = tokio::select! {
                        ticket = rx.recv() => Ok(ticket),
                        result = input.message() => match result {
                            Ok(None) => Ok(None),
                            Ok(Some(_)) => Err(Status::invalid_argument("收到未请求的额度确认")),
                            Err(error) => Err(error),
                        }
                    }?;
                    let Some(ticket) = ticket else { break };
                    if ticket.ack.is_closed() { continue; }
                    *pending = Some(ticket.payload);
                    Some(ticket.ack)
                };
                let payload = pending.as_ref().unwrap();
                let identity = channel.identity(payload);
                yield QuotaPacket { identity: identity.clone(), payload: payload.clone() }.encode_to_vec();
                let data = tokio::time::timeout(TIMEOUT, input.message()).await
                    .map_err(|_| Status::deadline_exceeded("额度确认超时"))??
                    .ok_or_else(|| Status::unavailable("额度确认流已中断"))?;
                let packet = QuotaPacket::decode(data.as_slice())
                    .map_err(|_| Status::invalid_argument("无效额度确认"))?;
                if packet.identity != identity || !packet.payload.is_empty() {
                    Err(Status::invalid_argument("额度确认身份不匹配"))?;
                }
                *pending = None;
                if let Some(ack) = ack {
                    let _ = ack.send(());
                }
            }
            drop(connection);
        }))
    }
}

impl QuotaStream {
    pub async fn ready(&self) -> super::Result<()> {
        tokio::time::timeout(Duration::from_secs(10), self.connected())
            .await
            .map_err(|_| Error::new(tonic::Code::DeadlineExceeded, "主进程额度流未就绪"))?;
        Ok(())
    }
}

impl QuotaStream {
    pub fn confirm(&self, payload: Vec<u8>) -> super::Result<()> {
        let confirmed = self.worker.block_on(async {
            tokio::time::timeout(TIMEOUT, async {
                let (ack, reply) = oneshot::channel();
                self.connected()
                    .await
                    .send(Ticket { payload, ack })
                    .await
                    .ok()?;
                reply.await.ok()
            })
            .await
        });
        if !matches!(confirmed, Ok(Some(()))) {
            return Err(Error::internal("主进程未确认额度"));
        }
        Ok(())
    }
}
