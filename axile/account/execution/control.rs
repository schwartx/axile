use crate::runtime::{clock::Clock, Error, Result};
use axile_accounting::session::Interruption;
use serde_json::json;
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

enum Stop<'a> {
    Disconnect(&'a str),
    Ledger(&'a Interruption),
    Operator(&'a str, Option<&'a str>),
    Timeout(i64),
}

impl State {
    fn stop<'a>(
        &'a self,
        interruption: Option<&'a Interruption>,
        clock: &Clock,
    ) -> Option<Stop<'a>> {
        if let Some(reason) = &self.failure {
            Some(Stop::Disconnect(reason))
        } else if let Some(cause) = interruption {
            Some(Stop::Ledger(cause))
        } else if let Some((mode, reason)) = &self.operator {
            Some(Stop::Operator(mode, reason.as_deref()))
        } else if self.seconds > 0 && clock.monotonic() >= self.started + self.seconds as f64 {
            Some(Stop::Timeout(self.seconds))
        } else {
            None
        }
    }
}

pub struct Control {
    pub clock: Arc<Clock>,
    state: Mutex<State>,
    pub wake: Arc<Notify>,
    pub(super) executor: Mutex<std::sync::Weak<super::executor::Executor>>,
}

impl Control {
    pub fn new(clock: Arc<Clock>) -> Self {
        Self {
            clock,
            state: Mutex::default(),
            wake: Arc::default(),
            executor: Mutex::default(),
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
        self.wake.notify_one();
    }
    pub fn disconnect(&self, reason: String) {
        self.state.lock().unwrap().failure = Some(reason);
        self.wake.notify_one();
    }
    // 推进引擎只需要知道是否停止，以及是否同时撤单。
    pub fn stop_requested(&self, interruption: Option<&Interruption>) -> Option<bool> {
        self.state
            .lock()
            .unwrap()
            .stop(interruption, &self.clock)
            .map(|stop| matches!(stop, Stop::Operator("cancel_pending", _)))
    }

    pub fn checkpoint(&self, interruption: Option<&Interruption>) -> Result<()> {
        let mut state = self.state.lock().unwrap();
        let Some(stop) = state.stop(interruption, &self.clock) else {
            return Ok(());
        };
        // 同一次停止可经过多个检查点。只在首次应答记录触发事实，旧单的回报仍归原执行。
        if state.stop_ack.is_none() {
            match stop {
                Stop::Ledger(Interruption::ExternalOrder((symbol, order))) => {
                    // @trace 检测到本轮之外的委托或成交 {symbol} {order}，停止调仓
                    trace!(symbol, order);
                }
                Stop::Ledger(Interruption::SendUnknown((symbol, order))) => {
                    // @trace 发送结果未知，{symbol} 委托 {order} 归属待确认，停止发单
                    trace!(symbol, order);
                }
                Stop::Timeout(seconds) => {
                    // @trace 执行达到总超时 {seconds} 秒
                    trace!(seconds);
                }
                _ => {}
            }
        }
        let mut fields = match stop {
            Stop::Operator(mode, reason) => {
                json!({"trigger":"operator","mode":mode,"reason":reason})
            }
            Stop::Disconnect(reason) => {
                json!({"trigger":"disconnect","mode":"graceful","reason":reason})
            }
            Stop::Ledger(cause) => {
                json!({"trigger":cause.trigger(),"mode":"graceful","reason":cause.reason()})
            }
            Stop::Timeout(seconds) => {
                json!({"trigger":"timeout","mode":"graceful","reason":format!("执行总超时（{seconds}s）")})
            }
        };
        let ack = if matches!(stop, Stop::Operator(..)) {
            &mut state.operator_ack
        } else {
            &mut state.stop_ack
        };
        fields["acked_at"] = json!(ack.get_or_insert_with(|| self.clock.now()));
        Err(Error::terminated(fields))
    }
}
