//! 只保留当前未落库的累计额度。慢订阅者和重连订阅者都从最新快照继续。
pub mod charge;
pub(super) mod counters;
pub(super) mod dispatch;
pub mod session;

use super::{pb::QuotaPacket, server::Replies};
use axile_storage::QuotaMessage;
use prost::Message;
use std::sync::Arc;
use tokio::sync::watch;

#[derive(Clone)]
pub(crate) struct QuotaStream(watch::Sender<Option<Arc<QuotaPacket>>>);

impl QuotaStream {
    pub(super) fn new(instance_id: String) -> Self {
        let packet = QuotaPacket {
            instance_id,
            state: Some(Default::default()),
        };
        Self(watch::Sender::new(Some(Arc::new(packet))))
    }

    pub fn publish(&self, message: QuotaMessage) {
        self.0.send_modify(|state| {
            if let Some(snapshot) = state {
                Arc::make_mut(snapshot)
                    .state
                    .as_mut()
                    .unwrap()
                    .apply(message);
            }
        });
    }

    // 入队与出队本身不修改计数，仍要通知监控重新采样。
    pub(super) fn queue_changed(&self) {
        self.0.send_if_modified(|state| state.is_some());
    }

    pub(super) fn close(&self) {
        self.0.send_replace(None);
    }

    pub(super) fn serve(&self) -> Replies {
        let mut rx = self.0.subscribe();
        Box::pin(async_stream::stream! {
            loop {
                let snapshot = rx.borrow_and_update().clone();
                let Some(snapshot) = snapshot else { break };
                let bytes = snapshot.encode_to_vec();
                drop(snapshot);
                yield Ok(bytes);
                if rx.changed().await.is_err() { break; }
            }
        })
    }
}
