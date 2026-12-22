//! 只保留当前未落库的累计额度。慢订阅者和重连订阅者都从最新快照继续。
pub(super) mod counters;
pub(super) mod dispatch;
pub(super) mod risk;
pub(super) mod session;

use super::{pb::QuotaPacket, server::Replies};
use axile_storage::{QuotaMessage, QuotaState};
use prost::Message;
use std::sync::Arc;
use tokio::sync::watch;

#[derive(Clone)]
pub(crate) struct QuotaStream(watch::Sender<Option<Arc<QuotaState>>>);

impl QuotaStream {
    pub(super) fn new() -> Self {
        Self(watch::Sender::new(Some(Arc::default())))
    }

    pub fn publish(&self, message: QuotaMessage) {
        self.0.send_modify(|state| {
            if let Some(snapshot) = state {
                Arc::make_mut(snapshot).apply(message);
            }
        });
    }

    pub(super) fn close(&self) {
        self.0.send_replace(None);
    }

    pub(super) fn serve(&self, instance_id: String) -> Replies {
        let mut rx = self.0.subscribe();
        Box::pin(async_stream::stream! {
            loop {
                let snapshot = rx.borrow_and_update().clone();
                let Some(snapshot) = snapshot else { break };
                let payload = serde_json::to_vec(&*snapshot).expect("额度快照");
                drop(snapshot);
                yield Ok(QuotaPacket { instance_id: instance_id.clone(), payload }.encode_to_vec());
                if rx.changed().await.is_err() { break; }
            }
        })
    }
}
