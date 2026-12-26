//! 录制使用独立写线程，SDK 回报只投递当前段。切换连接后，旧回调不能写入下一段。
use super::{Binding, RawWriter, Shared, Stream};
use crate::runtime::{
    id,
    pb::{watch_request::Topic, ReplayStatus},
    Account,
};

use serde_json::{json, Value};
use std::{path::Path, sync::mpsc, thread, time::Duration};

#[derive(Default)]
pub(crate) struct Replay {
    worker: Option<thread::JoinHandle<()>>,
    connected: bool,
    status: ReplayStatus,
    current: Option<Session>,
    execution: Option<(String, Vec<String>)>,
}

struct Session {
    capture: Shared,
    stop: mpsc::Sender<()>,
}

impl Replay {
    fn stop(&mut self, account: &Account, failure: Option<&str>) {
        if let Some(session) = self.current.take() {
            account.ledger.set_replay(None);
            let _ = session.stop.send(());
        }
        self.status.recording_id = None;
        self.status.error = failure.map(String::from);
        self.status.state = if failure.is_some() {
            "error"
        } else if self.status.desired {
            "waiting_connection"
        } else {
            "disabled"
        }
        .into();
        account.notify(Topic::Recording);
    }

    fn record(&mut self, account: &Account, event: Value, end: Option<Vec<String>>) {
        if let Some(session) = &self.current {
            let mut capture = session.capture.lock().unwrap();
            let now = account.clock.time_us() as u64;
            let result = capture
                .admit(now, "/execution", event)
                .and_then(|_| match end {
                    Some(symbols) => capture.end(symbols, now),
                    None => Ok(()),
                });
            drop(capture);
            if result.is_err() {
                self.stop(account, Some("replay_capture_error"));
            }
        }
    }
}

impl Account {
    pub(crate) fn replay_status(&self) -> ReplayStatus {
        self.replay.lock().unwrap().status.clone()
    }

    pub(crate) fn configure_replay(&self) {
        let desired = self.config.lock().unwrap()["replay_recording_enabled"] == true;
        let mut replay = self.replay.lock().unwrap();
        replay.status.desired = desired;
        replay.update(self);
    }

    pub(crate) fn replay_connection(&self, connected: bool) {
        let mut replay = self.replay.lock().unwrap();
        replay.connected = connected;
        replay.update(self);
    }

    pub(crate) fn drain_replay(&self) {
        let worker = self.replay.lock().unwrap().worker.take();
        if let Some(worker) = worker {
            let _ = worker.join();
        }
    }

    pub(crate) fn replay_begin(&self, key: &str, mut symbols: Vec<String>) {
        let mut replay = self.replay.lock().unwrap();
        symbols.sort_unstable();
        symbols.dedup();
        if replay.current.is_some() {
            replay.record(
                self,
                json!({"execution_id":key,"symbols":symbols,"phase":"start"}),
                None,
            );
        }
        // 执行中开启录制或重连时，下一段仍需知道正在执行的品种。
        replay.execution = Some((key.into(), symbols));
    }

    pub(crate) fn replay_end(&self, reason: &str) {
        let mut replay = self.replay.lock().unwrap();
        if let Some((key, symbols)) = replay.execution.take() {
            replay.record(
                self,
                json!({"execution_id":key,"phase":"end","ending_reason":reason}),
                Some(symbols),
            );
        }
    }
}

fn context(account: &Account) -> Value {
    let config = account.config.lock().unwrap();
    let data = &config["account_config"];
    let descriptor = account.plugin.descriptor();
    let mut ctx = json!({"schema_version":2,"broker_type":account.plugin.id(),"units":descriptor["units"],"currency":descriptor["currency"]});
    if let Some(mode @ ("live" | "kq" | "sim")) = data["account_mode"].as_str() {
        ctx["account_mode"] = json!(mode);
        ctx["environment"] = json!(if mode == "live" { "live" } else { "demo" });
    } else {
        ctx["environment"] = json!(match data["network"].as_str() {
            Some("mainnet") => "live",
            Some("testnet") => "demo",
            _ => "unknown",
        });
    }
    ctx
}

fn write(
    account: &Account,
    id: &str,
    capture: Shared,
    rx: mpsc::Receiver<()>,
) -> axile_replay::ReplayResult<()> {
    let root = Path::new(&account.path).parent().unwrap().join("replay");
    let context = context(account).to_string();
    let interval = Duration::from_millis(100);
    let writer = loop {
        match RawWriter::new(&root, account.account_id as u64, id, &context) {
            Ok(writer) => break writer,
            Err(e) if e.code == "REPLAY_BUSY" => {
                if !matches!(
                    rx.recv_timeout(interval),
                    Err(mpsc::RecvTimeoutError::Timeout)
                ) {
                    return Ok(());
                }
            }
            Err(e) => return Err(e),
        }
    };
    capture.lock().unwrap().start(writer)?;
    {
        let mut state = account.replay.lock().unwrap();
        if state.status.recording_id.as_deref() == Some(id) {
            state.status.state = "recording".into();
            account.notify(Topic::Recording);
        }
    }
    let mut result = Ok(());
    while matches!(
        rx.recv_timeout(interval),
        Err(mpsc::RecvTimeoutError::Timeout)
    ) {
        result = capture.lock().unwrap().poll(account.clock.time_us() as u64);
        if result.is_err() {
            break;
        }
    }
    Stream::finish(&capture, result.is_err())?;
    result
}

impl Replay {
    fn update(&mut self, account: &Account) {
        if !self.connected || !self.status.desired {
            self.stop(account, None);
            return;
        }
        if self.current.is_some() {
            return;
        }
        let id = id();
        let owner = account.owner.clone();
        let capture = Stream::new();
        account
            .ledger
            .set_replay(Some(Binding::new(capture.clone(), account.clock.clone())));
        let (stop, rx) = mpsc::channel();
        self.current = Some(Session {
            capture: capture.clone(),
            stop,
        });
        self.status = ReplayStatus {
            desired: true,
            state: "starting".into(),
            recording_id: Some(id.clone()),
            ..Default::default()
        };
        if let Some((key, symbols)) = &self.execution {
            let carry = json!({"execution_id":key,"symbols":symbols,"phase":"carry_in","source":"worker_cache"});
            self.record(account, carry, None);
        }
        let previous = self.worker.take();
        let worker = thread::Builder::new()
            .name("axile-replay".into())
            .spawn(move || {
                // 写入线程独占账户目录。交接在后台等待，不阻塞交易回调。
                if let Some(worker) = previous {
                    let _ = worker.join();
                }
                let Some(account) = owner.upgrade() else {
                    return;
                };
                let op =
                    crate::runtime::trace::Operation::new(account.account_id, id.clone(), "replay");
                let result = op.run(|| {
                    // @trace 开始保存回放
                    trace!();
                    write(&account, &id, capture, rx)
                });
                if result.is_err() {
                    op.run(|| {
                        // @trace 录制中断
                        trace!()
                    });
                    let mut state = account.replay.lock().unwrap();
                    if state.status.recording_id.as_ref() == Some(&id) {
                        state.stop(&account, Some("replay_writer_error"));
                    }
                }
            });
        match worker {
            Ok(worker) => self.worker = Some(worker),
            Err(_) => self.stop(account, Some("replay_writer_start_error")),
        }
        account.notify(Topic::Recording);
    }
}
