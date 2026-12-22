//! Bind the account capture to the same FIFO as executor events. Never
//! serialize broker payloads, diagnostic strings or credentials from ledger rows.
use super::ledger::{OrderData, TradeData};
use axile_accounting::{activity, WalletRow};
use axile_accounting::{resident::Resident, session::FillKey};
use axile_replay::ReplayResult;
use axile_replay::{Drain, RawWriter, Recorder, ReplayError};
#[cfg(feature = "python")]
use pyo3::types::{PyBool, PyDict, PyInt, PyList, PyString};
#[cfg(feature = "python")]
use pyo3::{
    exceptions::{PyBlockingIOError, PyValueError},
    prelude::*,
};
use serde::Serialize;
use serde_json::{json, Value};
#[cfg(feature = "python")]
use std::path::Path;
use std::sync::{Arc, Mutex};
mod account;
mod input;
pub(crate) use account::Replay;
use input::{Fact, Input, Snapshot};
#[cfg(feature = "python")]
fn error(e: ReplayError) -> PyErr {
    match e.code.as_str() {
        "REPLAY_BUSY" => PyBlockingIOError::new_err("replay_writer_busy"),
        "REPLAY_BUDGET" => PyValueError::new_err("replay_capture_budget"),
        "REPLAY_DISK_SPACE" => PyValueError::new_err("replay_disk_space_low"),
        _ => PyValueError::new_err("replay_writer_error"),
    }
}

type Shared = Arc<Mutex<Stream>>;

struct Stream {
    queue: Option<Recorder<Box<Fact>>>,
    drain: Option<Drain>,
    failed: bool,
    policy: axile_replay::CapturePolicy,
}

impl Stream {
    fn new() -> Shared {
        Arc::new(Mutex::new(Self {
            queue: Some(Recorder::new()),
            drain: None,
            failed: false,
            policy: Default::default(),
        }))
    }
    fn start(&mut self, writer: RawWriter) -> ReplayResult<()> {
        self.drain = Some(self.queue()?.start(writer)?);
        Ok(())
    }
    fn end(&mut self, symbols: Vec<String>, time: u64) -> ReplayResult<()> {
        self.policy.end(symbols, time)?;
        self.queue()?.seal()
    }
    fn poll(&mut self, time: u64) -> ReplayResult<()> {
        if self.failed || self.drain.as_ref().is_some_and(Drain::stopped) {
            return Err(stopped());
        }
        self.queue()?.poll(time)?;
        if self.policy.expire(time) {
            self.queue()?.seal()?;
        }
        Ok(())
    }
    fn finish(stream: &Shared, abort: bool) -> ReplayResult<()> {
        let mut state = stream.lock().unwrap();
        let mut queue = state.queue.take().ok_or_else(stopped)?;
        if abort || state.failed {
            queue.abort();
        }
        let drain = state.drain.take().ok_or_else(stopped)?;
        drop(state);
        queue.finish(drain)
    }
}

#[cfg(feature = "python")]
#[pyclass(name = "ReplayCapture", module = "axile.shared._native._trading")]
pub(crate) struct Capture {
    stream: Shared,
    clock: Option<Py<PyAny>>,
}

#[cfg(feature = "python")]
#[pymethods]
impl Capture {
    #[new]
    fn new(clock: Option<Py<PyAny>>) -> Self {
        Self {
            stream: Stream::new(),
            clock,
        }
    }
    #[staticmethod]
    fn open(
        py: Python<'_>,
        root: &str,
        account: u64,
        recording: &str,
        context: &str,
    ) -> PyResult<PendingWriter> {
        py.detach(|| RawWriter::new(Path::new(root), account, recording, context))
            .map(|writer| PendingWriter(Some(writer)))
            .map_err(error)
    }
    fn start(&mut self, mut writer: PyRefMut<'_, PendingWriter>) -> PyResult<()> {
        let writer = writer.0.take().ok_or_else(|| error(stopped()))?;
        self.stream.lock().unwrap().start(writer).map_err(error)
    }
    #[getter]
    fn sequence(&self) -> u64 {
        self.stream
            .lock()
            .unwrap()
            .queue
            .as_ref()
            .map_or(0, Recorder::sequence)
    }
    #[pyo3(signature = (time, topic, data, received=None))]
    #[cfg(feature = "python")]
    fn observe(
        &mut self,
        time: u64,
        topic: &str,
        data: &Bound<'_, PyAny>,
        received: Option<i64>,
    ) -> PyResult<()> {
        observe(&self.stream, time, topic, data, received)
    }
    fn relevant(&self, symbol: &str, time: u64) -> bool {
        self.stream.lock().unwrap().policy.relevant(symbol, time)
    }
    fn end(&self, symbols: Vec<String>, time: u64) -> PyResult<()> {
        self.stream
            .lock()
            .unwrap()
            .end(symbols, time)
            .map_err(error)
    }
    fn seal(&self) -> PyResult<()> {
        self.stream
            .lock()
            .unwrap()
            .queue()
            .and_then(|q| q.seal())
            .map_err(error)
    }
    fn poll(&self, time: u64) -> PyResult<()> {
        self.stream.lock().unwrap().poll(time).map_err(error)
    }
    fn finish(&self, py: Python<'_>, abort: bool) -> PyResult<()> {
        let stream = self.stream.clone();
        py.detach(move || Stream::finish(&stream, abort))
            .map_err(error)
    }
}

#[cfg(feature = "python")]
fn observe(
    stream: &Shared,
    time: u64,
    topic: &str,
    data: &Bound<'_, PyAny>,
    received: Option<i64>,
) -> PyResult<()> {
    let value = if let Some(received) = received {
        let q = data.cast::<super::price::PyPrice>()?.get();
        if topic.strip_prefix("/quote/") != Some(q.row.0.as_str()) {
            return Err(PyValueError::new_err("replay_invalid_quote"));
        }
        let Some(value) = input::quote(q, received) else {
            return Ok(());
        };
        value
    } else {
        primitive(data.cast::<PyDict>()?.as_any(), 0)?
    };
    stream
        .lock()
        .unwrap()
        .admit(time, topic, value)
        .map_err(error)
}
#[cfg(feature = "python")]
#[pyclass(unsendable)]
struct PendingWriter(Option<RawWriter>);
fn stopped() -> ReplayError {
    axile_replay::failure("WRITER", "replay_writer_error")
}

fn footprint(v: &Value) -> usize {
    match v {
        Value::String(s) => s.capacity(),
        Value::Object(m) => m
            .iter()
            .map(|(k, v)| k.capacity() + 128 + footprint(v))
            .sum(),
        Value::Array(a) => {
            a.capacity() * std::mem::size_of::<Value>() + a.iter().map(footprint).sum::<usize>()
        }
        Value::Number(_) => 32,
        _ => 0,
    }
}
impl Stream {
    fn admit(&mut self, time: u64, topic: &str, value: Value) -> ReplayResult<()> {
        if self.policy.prepare(topic, &value)? {
            let boundary =
                json!({"symbol":topic.rsplit('/').next(),"streams":[topic],"boundary":"start"});
            self.push(time, "/capture", boundary)?;
        }
        self.push(time, topic, value)?;
        Ok(())
    }
    fn push(&mut self, time: u64, topic: &str, data: Value) -> ReplayResult<()> {
        let size = footprint(&data);
        self.queue()?.observe(
            time,
            topic,
            Box::new(Fact::Broker(data)),
            size + size_of::<Fact>(),
        )
    }
    fn queue(&mut self) -> ReplayResult<&mut Recorder<Box<Fact>>> {
        self.queue.as_mut().ok_or_else(stopped)
    }
}
// Only primitives from freeze_data reach this adapter. No JSON round trip on the producer.
#[cfg(feature = "python")]
fn primitive(v: &Bound<'_, PyAny>, depth: u8) -> PyResult<Value> {
    if depth > 32 {
        return Err(PyValueError::new_err("replay_structure_budget"));
    }
    if v.is_none() {
        return Ok(Value::Null);
    }
    if let Ok(d) = v.cast::<PyDict>() {
        return d
            .iter()
            .map(|(k, x)| Ok((k.extract::<String>()?, primitive(&x, depth + 1)?)))
            .collect::<PyResult<serde_json::Map<_, _>>>()
            .map(Value::Object);
    }
    if let Ok(items) = v.cast::<PyList>() {
        return items
            .iter()
            .map(|x| primitive(&x, depth + 1))
            .collect::<PyResult<Vec<_>>>()
            .map(Value::Array);
    }
    if v.is_instance_of::<PyString>() {
        return Ok(v.extract::<String>()?.into());
    }
    if v.is_instance_of::<PyBool>() {
        return Ok(v.extract::<bool>()?.into());
    }
    if v.is_instance_of::<PyInt>() {
        return Ok(v.extract::<i64>()?.into());
    }
    Ok(v.extract::<f64>()?.into())
}

pub(crate) type Cursor = (u64, Vec<FillKey>);

pub(crate) struct Binding {
    stream: Shared,
    now: Box<dyn Fn() -> Option<u64> + Send + Sync>,
}
impl Binding {
    fn new(
        stream: Shared,
        now: impl Fn() -> Option<u64> + Send + Sync + 'static,
        book: &Resident,
    ) -> Self {
        let binding = Self {
            stream,
            now: Box::new(now),
        };
        binding.capture_assets(book);
        for row in book.pending(None) {
            binding.capture(None, |c| c.order(&OrderData::from(row), "report"));
        }
        binding
    }
    #[cfg(feature = "python")]
    pub fn standalone(py: Python<'_>, handle: Py<Capture>, book: &Resident) -> Self {
        let capture = handle.borrow(py);
        let stream = capture.stream.clone();
        if let Some(clock) = &capture.clock {
            let clock = clock.clone_ref(py);
            Self::new(
                stream,
                move || {
                    Python::attach(|py| clock.call0(py).and_then(|v| v.extract::<u64>(py)).ok())
                },
                book,
            )
        } else {
            use crate::runtime::clock;
            let clock = clock::installed().unwrap_or_else(|| clock::Clock::new(None));
            Self::new(stream, move || clock.time_us().try_into().ok(), book)
        }
    }
    pub(crate) fn quote(&self, q: &crate::runtime::price::PriceData) {
        self.observe(&format!("/quote/{}", q.row.0), |time| input::quote(q, time));
    }
    pub(crate) fn capture_invalidated(&self, keys: &[axile_accounting::resident::Key]) {
        for key in keys {
            self.capture(None, |c| c.missing(key));
        }
    }
    pub(crate) fn observe(&self, topic: &str, data: impl FnOnce(i64) -> Option<Value>) {
        let Some(now) = (self.now)() else {
            return;
        };
        let mut stream = self.stream.lock().unwrap();
        if let Some(symbol) = topic
            .strip_prefix("/quote/")
            .or_else(|| topic.strip_prefix("/market_trade/"))
        {
            if !stream.policy.relevant(symbol, now) {
                return;
            }
        }
        if let Some(data) = data(now as i64) {
            if stream.admit(now, topic, data).is_err() {
                stream.failed = true;
            }
        }
    }
    pub(in crate::runtime) fn command<T>(
        &self,
        execution: Option<&str>,
        mut fields: Value,
        send: impl FnOnce() -> crate::runtime::Result<T>,
        complete: impl FnOnce(&mut Value, &T),
    ) -> crate::runtime::Result<T> {
        fields["command_id"] = json!(crate::runtime::id());
        fields["origin"] = json!(if execution.is_some() {
            "execution"
        } else {
            "manual"
        });
        if let Some(key) = execution {
            fields["execution_id"] = json!(key);
        }
        fields["phase"] = json!("request");
        self.observe("/command", |_| Some(fields.clone()));
        let result = send();
        match &result {
            Ok(value) => {
                fields["phase"] = json!("result");
                complete(&mut fields, value);
            }
            Err(error) => {
                fields["phase"] = json!("error");
                fields["error_type"] = json!(error.reason().unwrap_or("BrokerError"));
            }
        }
        self.observe("/command", |_| Some(fields));
        result
    }
    pub(crate) fn capture_assets(&self, book: &Resident) {
        if let Ok(view) = book.read_assets(None, book.execution()) {
            self.capture(None, |c| c.assets(view));
        }
    }
    pub(crate) fn cursor(&self, book: &Resident) -> Cursor {
        (
            book.order_version(),
            book.pending_fill_keys().cloned().collect(),
        )
    }

    #[cfg(feature = "python")]
    pub(crate) fn capture_orders(
        &self,
        book: &Resident,
        rows: &[Py<OrderData>],
        accepted: &[usize],
        missing: Vec<axile_accounting::resident::Key>,
    ) {
        for &index in accepted {
            self.capture_order(book, rows[index].get(), "report");
        }
        for key in missing {
            self.capture(None, |c| c.missing(&key));
        }
    }

    fn current_order(&self, book: &Resident, row: &OrderData) -> Option<OrderData> {
        let key = &row.row.0;
        let current = book.session.get(key)?;
        Some(OrderData {
            row: current.row(key),
            execution_id: row.execution_id.clone(),
        })
    }
    pub(crate) fn capture_order(&self, book: &Resident, row: &OrderData, phase: &'static str) {
        self.capture(None, |c| {
            c.order(self.current_order(book, row).as_ref().unwrap_or(row), phase)
        });
    }

    pub(crate) fn capture_resolved(&self, book: &Resident, (_, keys): Cursor) {
        for key in keys {
            if let Some(row) = book.booked_trade(&key) {
                self.capture(None, |c| c.trade(&row, None));
            }
        }
    }

    pub(crate) fn capture_fill(
        &self,
        book: &Resident,
        trade: &TradeData,
        paired: Option<&OrderData>,
        delivered: bool,
        (version, pending): &mut Cursor,
    ) {
        let changed = paired
            .filter(|_| book.order_version() != *version)
            .and_then(|order| self.current_order(book, order));
        if !delivered {
            if let Some(order) = changed {
                self.capture(None, |c| c.order(&order, "report"));
            }
            return;
        }
        let mut key = trade.row.0.clone();
        key.3 = activity::fill_id(&key).to_owned();
        pending.retain(|k| k != &key);
        self.capture_resolved(book, (*version, std::mem::take(pending)));
        let fact = book.booked_trade(&key);
        self.capture(changed.as_ref(), |c| {
            c.trade(fact.as_ref().unwrap_or(&trade.row), paired)
        });
    }

    pub(crate) fn capture_cash(&self, cash: (f64, f64), revision: u64) {
        self.capture(None, |c| c.cash(cash, revision));
    }
    pub(crate) fn capture_wallet(&self, positions: &[WalletRow], updates: &[(String, f64)]) {
        self.capture(None, |c| c.wallet(positions.iter(), updates));
    }
    fn capture(
        &self,
        paired: Option<&OrderData>,
        build: impl FnOnce(&mut Snapshot<'_>) -> Option<Input>,
    ) {
        let Some(time) = (self.now)() else {
            self.stream.lock().unwrap().failed = true;
            return;
        };
        let mut capture = self.stream.lock().unwrap();
        if capture.failed {
            return;
        }
        if capture.deliver(time, paired, build).is_none() {
            capture.failed = true;
            if let Some(queue) = capture.queue.as_mut() {
                queue.abort();
            }
        }
    }
}
impl Stream {
    fn deliver(
        &mut self,
        time: u64,
        paired: Option<&OrderData>,
        build: impl FnOnce(&mut Snapshot<'_>) -> Option<Input>,
    ) -> Option<()> {
        let queue = self.queue.as_mut()?;
        if queue.stopped() {
            return None;
        }
        let wrap = |input| {
            Box::new(Fact::Ledger {
                source: "account_ledger",
                // Schema v2 readers require a fixed order scope within a recording.
                sync_generation: 0,
                input,
            })
        };
        let mut snapshot = Snapshot {
            policy: &mut self.policy,
            bytes: size_of::<Fact>(),
        };
        let input = build(&mut snapshot)?;
        if let Some(row) = paired {
            let order = snapshot.order(row, "report")?;
            queue
                .frame(
                    time,
                    wrap(order),
                    wrap(input),
                    snapshot.bytes + size_of::<Fact>(),
                )
                .ok()
        } else {
            queue
                .observe(time, input.topic(), wrap(input), snapshot.bytes)
                .ok()
        }
    }
}
