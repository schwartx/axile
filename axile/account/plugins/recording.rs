//! Record the consumed stream (including actual timer expiry).
//! Broker facts stay in their existing streams. Never log plugin checkpoint data.
use super::*;
use serde_json::json;

impl Delivery {
    pub(super) fn fact(&self) -> Value {
        match &self.event {
            Event::Advance(_) => Value::Null,
            Event::Reconciled {
                day,
                position,
                positions,
                open,
            } => json!({
                "day":day,"positions":positions,"position":position,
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
            Event::Position(Some((symbol, p))) => json!({"symbol":symbol,"position":p}),
            Event::Position(None) => json!({"position":null}),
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
            Event::Session {
                symbol,
                open,
                until_us,
            } => json!({"symbol":symbol, "open":open, "until_us":until_us}),
            Event::Stale(symbol) => json!({"symbol":symbol}),
            Event::Paused => json!("paused"),
            Event::Resumed => json!("resumed"),
        }
    }
}

impl Slot {
    pub fn report_failure(&self) {
        let health = self.health();
        if let Some(reason) = health.fault {
            let generation = self.api.owner().instance.get();
            // @trace 常驻实例异常，已阻断意图，需要核对后重建
            trace!(generation, reason);
            if let Some(replay) = self.ledger.replay() {
                replay.observe("/resident", |_| {
                    Some(json!({
                        "instance":self.api.owner().execution, "generation":generation,
                        "symbol":self.api.owner().symbol, "phase":"failed", "processed":health.processed
                    }))
                });
            }
        }
    }

    pub fn record(&self, input: &Delivery, previous: u64, committed: bool) {
        let Some(replay) = self.ledger.replay() else {
            return;
        };
        replay.observe("/resident", |_| {
            let mut fact = input.fact();
            if matches!(input.event, Event::Reconciled { .. }) {
                fact["restored"] = json!(previous);
            }
            Some(json!({
                "instance":self.api.owner().execution,"symbol":self.api.owner().symbol,"generation":self.api.owner().instance.get(),
                "sequence":input.sequence,"time_us":input.time_us,"event":fact,"committed":committed
            }))
        });
    }
}
