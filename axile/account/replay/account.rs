//! 录制使用独立写线程，SDK 回报只投递当前段。切换连接后，旧回调不能写入下一段。
use super::{Binding, RawWriter, Shared, Stream};
use crate::runtime::{
    id,
    pb::{watch_request::Topic, ReplayStatus},
    Account,
};

use serde_json::{json, Value};
use std::{
    path::Path,
    sync::{mpsc, Arc, Mutex, OnceLock, Weak},
    thread,
    time::Duration,
};

pub(crate) struct Replay {
    weak: Weak<Replay>,
    owner: OnceLock<Weak<Account>>,
    state: Mutex<State>,
    workers: Mutex<Vec<thread::JoinHandle<()>>>,
}

#[derive(Default)]
struct State {
    connected: bool,
    status: ReplayStatus,
    current: Option<Session>,
    execution: Option<(String, Vec<String>)>,
}

struct Session {
    capture: Shared,
    stop: mpsc::Sender<()>,
}

impl State {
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
            let now = account.clock.time_us() as u64;
            let mut capture = session.capture.lock().unwrap();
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

impl Replay {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new_cyclic(|weak| Self {
            weak: weak.clone(),
            owner: Default::default(),
            state: Default::default(),
            workers: Default::default(),
        })
    }
}
impl Replay {
    pub(crate) fn bind(&self, account: &Arc<Account>) {
        let _ = self.owner.set(Arc::downgrade(account));
        let enabled = account.config.lock().unwrap()["replay_recording_enabled"] == true;
        self.configure(account, enabled);
    }

    pub(crate) fn status(&self) -> ReplayStatus {
        self.state.lock().unwrap().status.clone()
    }
    pub(crate) fn configure(&self, account: &Account, enabled: bool) {
        let mut state = self.state.lock().unwrap();
        state.status.desired = enabled;
        if !enabled || !state.connected {
            state.stop(account, None);
        } else {
            self.start(account, &mut state);
        }
    }

    pub(crate) fn attach(&self, account: &Account) {
        let mut state = self.state.lock().unwrap();
        state.connected = true;
        if state.status.desired {
            self.start(account, &mut state);
        }
    }

    pub(crate) fn detach(&self) {
        let Some(account) = self.owner.get().and_then(Weak::upgrade) else {
            return;
        };
        let mut state = self.state.lock().unwrap();
        state.connected = false;
        state.stop(&account, None);
    }

    pub(crate) fn close(&self) {
        self.detach();
        for worker in self.workers.lock().unwrap().drain(..) {
            let _ = worker.join();
        }
    }

    pub(crate) fn begin(&self, key: &str, symbols: Vec<&str>) {
        let Some(account) = self.owner.get().and_then(Weak::upgrade) else {
            return;
        };
        let mut state = self.state.lock().unwrap();
        if !state.status.desired {
            return;
        }
        let mut symbols: Vec<_> = symbols.into_iter().map(String::from).collect();
        symbols.sort();
        symbols.dedup();
        state.record(
            &account,
            json!({"execution_id":key,"symbols":symbols,"phase":"start"}),
            None,
        );
        state.execution = Some((key.to_owned(), symbols));
    }
    pub(crate) fn end(&self, key: &str, reason: &str) {
        let Some(account) = self.owner.get().and_then(Weak::upgrade) else {
            return;
        };
        let mut state = self.state.lock().unwrap();
        if let Some((_, symbols)) = state.execution.take() {
            state.record(
                &account,
                json!({"execution_id":key,"phase":"end","ending_reason":reason}),
                Some(symbols),
            );
        }
    }
}

fn context(account: &Account) -> Value {
    let config = account.config.lock().unwrap();
    let data = &config["account_config"];
    let descriptor = account.descriptor();
    let mut ctx = json!({"schema_version":2,"broker_type":account.broker_type,"units":descriptor["units"],"currency":descriptor["currency"]});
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
    replay: &Replay,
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
        let mut state = replay.state.lock().unwrap();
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
    fn start(&self, account: &Account, state: &mut State) {
        if state.current.is_some() {
            return;
        }
        let id = id();
        let owner = self.owner.get().unwrap().clone();
        let capture = Stream::new();
        let clock = account.clock.clone();
        let binding = Binding::new(
            capture.clone(),
            move || clock.time_us().try_into().ok(),
            &account.ledger.lock(),
        );
        account.ledger.set_replay(Some(Arc::new(binding)));
        let (stop, rx) = mpsc::channel();
        state.current = Some(Session {
            capture: capture.clone(),
            stop,
        });
        state.status = ReplayStatus {
            desired: true,
            state: "starting".into(),
            recording_id: Some(id.clone()),
            ..Default::default()
        };
        if let Some((key, symbols)) = &state.execution {
            let carry = json!({"execution_id":key,"symbols":symbols,"phase":"carry_in","source":"worker_cache"});
            state.record(account, carry, None);
        }
        let replay = self.weak.upgrade().unwrap();
        let worker = thread::Builder::new()
            .name("axile-replay".into())
            .spawn(move || {
                let Some(account) = owner.upgrade() else {
                    return;
                };
                if let Err(issue) = write(&replay, &account, &id, capture, rx) {
                    eprintln!("录制失败 {issue}");
                    let mut state = replay.state.lock().unwrap();
                    if state.status.recording_id.as_ref() == Some(&id) {
                        state.stop(&account, Some("replay_writer_error"));
                    }
                }
            });
        match worker {
            Ok(worker) => {
                let mut workers = self.workers.lock().unwrap();
                workers.retain(|w| !w.is_finished());
                workers.push(worker);
            }
            Err(_) => state.stop(account, Some("replay_writer_start_error")),
        }
        account.notify(Topic::Recording);
    }
}
