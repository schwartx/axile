use crate::runtime::{clock::Clock, Error, Result};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use tokio::sync::Notify;

#[derive(Default)]
struct State {
    started: f64,
    seconds: i64,
    failure: Option<String>,
    operator: Option<(String, Option<String>)>,
    operator_ack: Option<String>,
    stop_ack: Option<String>,
}

pub(crate) struct Control {
    pub(crate) clock: Arc<Clock>,
    state: Mutex<State>,
    pub cancelled: Notify,
    pub wake: Arc<Notify>,
}

impl Control {
    pub fn new(clock: Arc<Clock>) -> Self {
        Self {
            clock,
            state: Mutex::default(),
            cancelled: Notify::new(),
            wake: Arc::default(),
        }
    }
    pub fn start(&self, seconds: i64) {
        let mut state = self.state.lock().unwrap();
        state.started = self.clock.monotonic();
        state.seconds = seconds;
    }
    pub fn elapsed(&self) -> f64 {
        self.clock.monotonic() - self.state.lock().unwrap().started
    }
    pub fn deadline(&self) -> Option<f64> {
        let state = self.state.lock().unwrap();
        (state.seconds > 0).then(|| state.started + state.seconds as f64)
    }
    pub fn terminate(&self, mode: &str, reason: Option<&str>) {
        self.state.lock().unwrap().operator = Some((mode.into(), reason.map(String::from)));
        self.cancelled.notify_one();
        self.wake.notify_one();
    }
    pub fn disconnect(&self, reason: String) {
        self.state.lock().unwrap().failure = Some(reason);
        self.cancelled.notify_one();
        self.wake.notify_one();
    }
    pub fn active(&self, interruption: Option<&str>) -> Option<Value> {
        let state = self.state.lock().unwrap();
        let mut data = if let Some(failure) = &state.failure {
            json!({"trigger":"disconnect","reason":failure})
        } else if let Some(reason) = interruption {
            json!({"trigger":"external_order","reason":reason})
        } else if let Some((mode, reason)) = &state.operator {
            return Some(json!({"trigger":"operator","reason":reason,"mode":mode}));
        } else if state.seconds > 0
            && self.clock.monotonic() >= state.started + state.seconds as f64
        {
            json!({"trigger":"timeout","reason":format!("执行总超时（{}s）",state.seconds)})
        } else {
            return None;
        };
        data["mode"] = json!("graceful");
        Some(data)
    }
    pub fn checkpoint(&self, interruption: Option<&str>) -> Result<()> {
        let Some(mut fields) = self.active(interruption) else {
            return Ok(());
        };
        let mut state = self.state.lock().unwrap();
        let ack = if fields["trigger"] == "operator" {
            &mut state.operator_ack
        } else {
            &mut state.stop_ack
        };
        fields["acked_at"] = json!(ack.get_or_insert_with(|| self.clock.now()));
        Err(Error::terminated(fields))
    }
}
