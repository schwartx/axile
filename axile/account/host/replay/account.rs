//! 录制使用独立写线程，SDK 回报只投递当前段。切换连接后，旧回调不能写入下一段。
use super::{error, Capture, RawWriter};
use crate::runtime::{
    id,
    pb::{watch_request::Topic, ReplayStatus},
    Account,
};
use pyo3::{prelude::*, types::PyDict};
use serde_json::{json, Value};
use std::{
    path::Path,
    sync::{mpsc, Arc, Mutex, OnceLock, Weak},
    thread,
    time::Duration,
};

pub(crate) struct Replay {
    weak:Weak<Replay>,
    ledger: Py<super::super::PyLedger>,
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
    ledger: Py<super::super::PyLedger>,
    capture: Py<Capture>,
    callback: Py<Observer>,
    stop: mpsc::Sender<()>,
}

#[pyclass(frozen)]
struct Observer {
    replay: Weak<Replay>,
    account: Weak<Account>,
    id: String,
}

#[pymethods]
impl Observer {
    fn __call__(&self, py: Python<'_>, topic: &str, data: &Bound<'_, PyDict>) {
        let Some(account) = self.account.upgrade() else {
            return;
        };
        let Some(replay)=self.replay.upgrade() else {return};
        let mut state = replay.state.lock().unwrap();
        if state.status.recording_id.as_ref() != Some(&self.id) {
            return;
        }
        let Some(session) = &state.current else {
            return;
        };
        let now = account.clock.time_us() as u64;
        let mut capture = session.capture.borrow_mut(py);
        if let Some(symbol) = topic
            .strip_prefix("/quote/")
            .or_else(|| topic.strip_prefix("/market_trade/"))
        {
            if !capture.relevant(symbol, now) {
                return;
            }
        } else if topic != "/command" {
            return;
        }
        let failed = capture.observe(now, topic, data).is_err();
        drop(capture);
        if failed {
            state.stop(py, &account, Some("replay_capture_error"));
        }
    }
}

impl State {
    fn stop(&mut self, py: Python<'_>, account: &Account, failure: Option<&str>) {
        if let Some(session) = self.current.take() {
            session.ledger.borrow_mut(py).bind_replay(py, None);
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

    fn record(
        &mut self,
        py: Python<'_>,
        account: &Account,
        event: Value,
        end: Option<Vec<String>>,
    ) {
        if let Some(session) = &self.current {
            let now = account.clock.time_us() as u64;
            let mut capture = session.capture.borrow_mut(py);
            let result = capture
                .admit(now, "/execution", event)
                .and_then(|_| match end {
                    Some(symbols) => capture.end(symbols, now),
                    None => Ok(()),
                });
            drop(capture);
            if result.is_err() {
                self.stop(py, account, Some("replay_capture_error"));
            }
        }
    }
}

impl Replay {
    pub(crate) fn new(ledger:Py<super::super::PyLedger>)->Arc<Self>{
        Arc::new_cyclic(|weak|Self{weak:weak.clone(),ledger, owner:Default::default(),state:Default::default(),workers:Default::default()})
    }
}
impl crate::runtime::plugin::Recording for Replay {
    fn bind(self:Arc<Self>, account: &Arc<Account>) {
        let _ = self.owner.set(Arc::downgrade(account));
        let enabled = account.config.lock().unwrap()["replay_recording_enabled"] == true;
        self.configure(account, enabled);
    }

    fn status(&self) -> ReplayStatus {
        self.state.lock().unwrap().status.clone()
    }
    fn configure(&self, account: &Account, enabled: bool) {
        Python::attach(|py| {
            let mut state = self.state.lock().unwrap();
            state.status.desired = enabled;
            if !enabled || !state.connected {
                state.stop(py, account, None);
            } else {
                self.start(py, account, &mut state);
            }
        });
    }

    fn attach(&self, account: &Account) {
        Python::attach(|py| {
            let mut state = self.state.lock().unwrap();
            state.connected = true;
            if state.status.desired {
                self.start(py, account, &mut state);
            }
        });
    }

    fn detach(&self) {
        let Some(account) = self.owner.get().and_then(Weak::upgrade) else {
            return;
        };
        Python::attach(|py| {
            let mut state = self.state.lock().unwrap();
            state.connected = false;
            state.stop(py, &account, None);
        });
    }

    fn close(&self) {
        self.detach();
        for worker in self.workers.lock().unwrap().drain(..) {
            let _ = worker.join();
        }
    }

    fn begin(&self, key: &str, symbols: Vec<&str>) {
        let Some(account) = self.owner.get().and_then(Weak::upgrade) else {
            return;
        };
        Python::attach(|py| {
            let mut state = self.state.lock().unwrap();
            if !state.status.desired {
                return;
            }
            let mut symbols: Vec<_> = symbols.into_iter().map(String::from).collect();
            symbols.sort();
            symbols.dedup();
            state.record(
                py,
                &account,
                json!({"execution_id":key,"symbols":symbols,"phase":"start"}),
                None,
            );
            state.execution = Some((key.to_owned(), symbols));
        });
    }
    fn end(&self, key: &str, reason: &str) {
        let Some(account) = self.owner.get().and_then(Weak::upgrade) else {
            return;
        };
        Python::attach(|py| {
            let mut state = self.state.lock().unwrap();
            if let Some((_, symbols)) = state.execution.take() {
                state.record(
                    py,
                    &account,
                    json!({"execution_id":key,"phase":"end","ending_reason":reason}),
                    Some(symbols),
                );
            }
        });
    }
}

fn context(account: &Account) -> Value {
    let config = account.config.lock().unwrap();
    let data = &config["account_config"];
    let descriptor = &account.settings["brokers"][&account.broker_type];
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
    replay:&Replay,
    account: &Account,
    id: &str,
    capture: Py<Capture>,
    rx: mpsc::Receiver<()>,
) -> PyResult<()> {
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
            Err(e) => return Err(error(e)),
        }
    };
    Python::attach(|py| -> PyResult<()> {
        let mut capture = capture.borrow_mut(py);
        capture.drain = Some(capture.queue()?.start(writer).map_err(error)?);
        Ok(())
    })?;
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
        result = Python::attach(|py| capture.borrow_mut(py).poll(account.clock.time_us() as u64));
        if result.is_err() {
            break;
        }
    }
    Python::attach(|py| capture.borrow_mut(py).finish(py, result.is_err()))?;
    result
}

impl Replay {
    pub fn observer(&self, py: Python<'_>) -> PyResult<Option<Py<PyAny>>> {
        Ok(self
            .state
            .lock()
            .unwrap()
            .current
            .as_ref()
            .map(|s| s.callback.clone_ref(py).into_any()))
    }

    fn start(&self, py: Python<'_>, account: &Account, state: &mut State) {
        if state.current.is_some() {
            return;
        }
        let id = id();
        let owner = self.owner.get().unwrap().clone();
        let Ok(capture) = Py::new(py, Capture::new(None)) else {
            return state.stop(py, account, Some("replay_bind_error"));
        };
        let Ok(callback) = Py::new(
            py,
            Observer {
                replay:self.weak.clone(),
                account: owner.clone(),
                id: id.clone(),
            },
        ) else {
            return state.stop(py, account, Some("replay_bind_error"));
        };
        self.ledger
            .borrow_mut(py)
            .bind_replay(py, Some(capture.clone_ref(py)));
        let (stop, rx) = mpsc::channel();
        state.current = Some(Session {
            ledger:self.ledger.clone_ref(py),
            capture: capture.clone_ref(py),
            callback,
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
            state.record(py, account, carry, None);
        }
        let replay=self.weak.upgrade().unwrap();
        let worker = thread::Builder::new()
            .name("axile-replay".into())
            .spawn(move || {
                let Some(account) = owner.upgrade() else {
                    return;
                };
                if let Err(issue) = write(&replay,&account, &id, capture, rx) {
                    eprintln!("录制失败 {issue}");
                    Python::attach(|py| {
                        let mut state = replay.state.lock().unwrap();
                        if state.status.recording_id.as_ref() == Some(&id) {
                            state.stop(py, &account, Some("replay_writer_error"));
                        }
                    });
                }
            });
        match worker {
            Ok(worker) => {
                let mut workers = self.workers.lock().unwrap();
                workers.retain(|w| !w.is_finished());
                workers.push(worker);
            }
            Err(_) => state.stop(py, account, Some("replay_writer_start_error")),
        }
        account.notify(Topic::Recording);
    }

}
