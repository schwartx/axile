//! Record the consumed stream (including coalescing and actual timer expiry).
//! Broker facts stay in their existing streams. Never log plugin checkpoint data.
use super::*;
use serde_json::json;

impl Delivery {
    pub(super) fn fact(&self) -> Value {
        match &self.event {
            Event::Reconciled {
                day,
                position,
                positions,
                open,
                checkpoint,
            } => json!({
                "day":day,"positions":positions,"position":position,"restored":checkpoint.processed,
                "orders":open.iter().map(|o|&o.key.1).collect::<Vec<_>>()
            }),
            Event::Connection(connected) => json!({"connected":connected}),
            Event::Quote(q) => {
                json!({"timestamp":q.timestamp,"seq":q.sim_seq,"book":q.row.as_ref()})
            }
            Event::Order(o) => {
                json!({"symbol":o.key.0,"order_id":o.key.1,"status":o.status,"filled":o.filled})
            }
            Event::Fill(f) => json!({"fill_key":f.0,"fill":f.1}),
            Event::Holding(symbol, p) => json!({"symbol":symbol,"position":p}),
            Event::QuoteExpired(symbol) => json!({"symbol":symbol}),
            Event::Position(p) => json!({"position":p}),
            Event::Target {
                execution,
                initial,
                target,
            } => json!({"execution":execution,"initial":initial,"target":target}),
            Event::Outcome { execution, status } => json!({"execution":execution,"outcome":status}),
            Event::Receipt { request_id, result } => {
                json!({"request_id":request_id,"result":result})
            }
            Event::Timer {
                key,
                due_us,
                expired,
            } => json!({"timer":key,"due_us":due_us,"expired":expired}),
            Event::Stale => json!("stale"),
            Event::Paused => json!("paused"),
            Event::Resumed => json!("resumed"),
        }
    }
}

impl Slot {
    pub fn report_failure(&self) {
        let health = self.health();
        if let Some(reason) = health.fault {
            let generation = self.generation;
            // @trace 常驻实例异常，已阻断意图，需要核对后重建
            trace!(generation, reason);
            if let Some(replay) = self.ledger.as_ref().and_then(|ledger| ledger.replay()) {
                replay.observe("/resident", |_| {
                    Some(json!({
                        "instance":self.spec.id, "generation":generation,
                        "symbol":self.spec.symbol, "phase":"failed", "processed":health.processed
                    }))
                });
            }
        }
    }

    pub fn record(&self, input: &Delivery, committed: bool) {
        let Some(replay) = self.ledger.as_ref().and_then(|ledger| ledger.replay()) else {
            return;
        };
        replay.observe("/resident", |_| {
            Some(json!({
                "instance":self.spec.id,"symbol":self.spec.symbol,"generation":self.generation,
                "sequence":input.sequence,"time_us":input.time_us,"event":input.fact(),"committed":committed
            }))
        });
    }
}
