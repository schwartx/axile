//! Tushare only offers snapshots. Keep the polling interval and duplicate
//! suppression private to this adapter, using the local broker's quota and clock.
use super::*;
use crate::runtime::execution::driver::Unsubscribe;
use std::collections::HashMap;

impl Broker {
    pub(super) fn subscribe_tushare(self: &Arc<Self>, symbols: Vec<String>) -> Unsubscribe {
        let weak = Arc::downgrade(self);
        let clock = self.host.clock.clone();
        let task = tokio::spawn(async move {
            let mut last = HashMap::new();
            while let Some(b) = weak.upgrade() {
                let Ok(a) = b.account() else { break };
                let live: Vec<_> = symbols
                    .iter()
                    .filter(|s| a.symbol_open(s).unwrap_or(false))
                    .collect();
                if !live.is_empty() {
                    let args = json!({"symbols":live});
                    let source = b.clone();
                    match a.blocking(move |_| source.query("quotes", args)).await {
                        Ok(response) => {
                            for q in response.quotes {
                                let key = (q.timestamp, q.row.clone());
                                if last.get(&q.row.0) != Some(&key) {
                                    last.insert(q.row.0.clone(), key);
                                    let _ = b.host.accept_quote(&a, q, QuoteSource::Push);
                                }
                            }
                        }
                        Err(e) => trace!(e.message),
                    }
                }
                drop(a);
                drop(b);
                clock
                    .wait_until(clock.time_us().saturating_add(1_000_000))
                    .await;
            }
        });
        Box::new(move || task.abort())
    }
}
