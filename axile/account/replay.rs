//! Bind the account capture to the same FIFO as executor events. Never
//! serialize broker payloads, diagnostic strings or credentials from ledger rows.
use super::ledger::facts::{PyOrder, PyTrade};
use axile_accounting::{activity, WalletRow};
use axile_accounting::{resident::Resident, session::FillKey};
use axile_replay::{Drain, RawWriter, Recorder, ReplayError};
use pyo3::types::{PyBool, PyDict, PyInt, PyList, PyString};
use pyo3::{
    exceptions::{PyBlockingIOError, PyValueError},
    prelude::*,
};
use serde::Serialize;
use serde_json::{json, Value};
use std::{
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};
mod input;
mod account;
pub(crate) use account::Replay;
use input::{Fact, Input, Snapshot};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

fn error(e: ReplayError) -> PyErr {
    match e.code.as_str() {
        "REPLAY_BUSY" => PyBlockingIOError::new_err("replay_writer_busy"),
        "REPLAY_BUDGET" => PyValueError::new_err("replay_capture_budget"),
        "REPLAY_DISK_SPACE" => PyValueError::new_err("replay_disk_space_low"),
        _ => PyValueError::new_err("replay_writer_error"),
    }
}

#[pyclass(name = "ReplayCapture", module = "axile.shared._native._trading")]
pub(crate) struct Capture {
    queue: Option<Recorder<Box<Fact>>>,
    drain: Option<Drain>,
    failed: Arc<AtomicBool>,
    clock: Option<Py<PyAny>>,
    policy: axile_replay::CapturePolicy,
}

#[pymethods]
impl Capture {
    #[new]
    fn new(clock: Option<Py<PyAny>>) -> Self {
        Self {
            queue: Some(Recorder::new()),
            drain: None,
            failed: Arc::default(),
            clock,
            policy: Default::default(),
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
        let writer = writer.0.take().ok_or_else(stopped)?;
        self.drain = Some(self.queue()?.start(writer).map_err(error)?);
        Ok(())
    }
    #[getter]
    fn sequence(&self) -> u64 {
        self.queue.as_ref().map_or(0, Recorder::sequence)
    }
    #[pyo3(signature = (time, topic, data, received=None))]
    fn observe(&mut self, time: u64, topic: &str, data: &Bound<'_, PyAny>, received: Option<i64>) -> PyResult<()> {
        let value = if let Some(received) = received {
            let quote = data.cast::<super::price::PyPrice>()?.get();
            if topic.strip_prefix("/quote/") != Some(quote.row.0.as_str()) {
                return Err(PyValueError::new_err("replay_invalid_quote"));
            }
            let Some(value) = input::quote(quote, received) else { return Ok(()) };
            value
        } else {
            primitive(data.cast::<PyDict>()?.as_any(), 0)?
        };
        self.admit(time, topic, value)
    }
    fn relevant(&self, symbol: &str, time: u64) -> bool {
        self.policy.relevant(symbol, time)
    }
    fn end(&mut self, symbols: Vec<String>, time: u64) -> PyResult<()> {
        self.policy.end(symbols, time).map_err(error)?;
        self.seal()
    }
    fn seal(&mut self) -> PyResult<()> {
        self.queue()?.seal().map_err(error)
    }
    fn poll(&mut self, time: u64) -> PyResult<()> {
        if self.failed.load(Ordering::Relaxed) || self.drain.as_ref().is_some_and(Drain::stopped) {
            return Err(stopped());
        }
        self.queue()?.poll(time).map_err(error)?;
        if self.policy.expire(time) {
            self.seal()?;
        }
        Ok(())
    }
    fn finish(&mut self, py: Python<'_>, abort: bool) -> PyResult<()> {
        let mut queue = self.queue.take().ok_or_else(stopped)?;
        if abort || self.failed.load(Ordering::Relaxed) {
            queue.abort();
        }
        let drain = self.drain.take().ok_or_else(stopped)?;
        py.detach(move || queue.finish(drain)).map_err(error)
    }
}
#[pyclass(unsendable)]
struct PendingWriter(Option<RawWriter>);
fn stopped() -> PyErr {
    PyValueError::new_err("replay_writer_error")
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
impl Capture {
    fn admit(&mut self, time: u64, topic: &str, value: Value) -> PyResult<()> {
        if self.policy.prepare(topic, &value).map_err(error)? {
            let boundary =
                json!({"symbol":topic.rsplit('/').next(),"streams":[topic],"boundary":"start"});
            self.push(time, "/capture", boundary)?;
        }
        self.push(time, topic, value)?;
        Ok(())
    }
    fn push(&mut self, time: u64, topic: &str, data: Value) -> PyResult<()> {
        let size = footprint(&data);
        self.queue()?
            .observe(
                time,
                topic,
                Box::new(Fact::Broker(data)),
                size + size_of::<Fact>(),
            )
            .map_err(error)
    }
    fn queue(&mut self) -> PyResult<&mut Recorder<Box<Fact>>> {
        self.queue.as_mut().ok_or_else(stopped)
    }
}
// Only primitives from freeze_data reach this adapter. No JSON round trip on the producer.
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
    handle: Py<Capture>,
    failed: Arc<AtomicBool>,
}
impl Binding {
    pub fn new(py: Python<'_>, handle: Py<Capture>, book: &Resident) -> Self {
        let failed = handle.borrow(py).failed.clone();
        let binding = Self { handle, failed };
        binding.capture_assets(book, py);
        for row in book.pending(None) {
            binding.capture(py, None, |c| c.order(&PyOrder::from(row), "report"));
        }
        binding
    }
    pub(crate) fn capture_invalidated(&self, keys: &[axile_accounting::resident::Key]) {
        Python::attach(|py| {
            for key in keys {
                self.capture(py, None, |c| c.missing(key));
            }
        });
    }
    pub(crate) fn capture_assets(&self, book: &Resident, py: Python<'_>) {
        if let Ok(view) = book.read_assets(None, book.execution()) {
            self.capture(py, None, |c| c.assets(view));
        }
    }
    pub(crate) fn cursor(&self, book: &Resident) -> Cursor {
        (
            book.order_version(),
            book.pending_fill_keys().cloned().collect(),
        )
    }

    pub(crate) fn capture_orders(
        &self,
        book: &Resident,
        py: Python<'_>,
        rows: &[Py<PyOrder>],
        accepted: &[usize],
        missing: Vec<axile_accounting::resident::Key>,
    ) {
        for &index in accepted {
            self.capture_order(book, py, rows[index].get(), "report");
        }
        for key in missing {
            self.capture(py, None, |c| c.missing(&key));
        }
    }

    fn current_order(&self, book: &Resident, row: &PyOrder) -> Option<PyOrder> {
        let key = &row.row.0;
        let current = book.session.get(key)?;
        Some(PyOrder {
            row: current.row(key),
            execution_id: row.execution_id.clone(),
        })
    }
    pub(crate) fn capture_order(
        &self,
        book: &Resident,
        py: Python<'_>,
        row: &PyOrder,
        phase: &'static str,
    ) {
        self.capture(py, None, |c| {
            c.order(self.current_order(book, row).as_ref().unwrap_or(row), phase)
        });
    }

    pub(crate) fn capture_resolved(&self, book: &Resident, py: Python<'_>, (_, keys): Cursor) {
        for key in keys {
            if let Some(row) = book.booked_trade(&key) {
                self.capture(py, None, |c| c.trade(&row, None));
            }
        }
    }

    pub(crate) fn capture_fill(
        &self,
        book: &Resident,
        py: Python<'_>,
        trade: &PyTrade,
        paired: Option<&PyOrder>,
        delivered: bool,
        (version, pending): &mut Cursor,
    ) {
        let changed = paired
            .filter(|_| book.order_version() != *version)
            .and_then(|order| self.current_order(book, order));
        if !delivered {
            if let Some(order) = changed {
                self.capture(py, None, |c| c.order(&order, "report"));
            }
            return;
        }
        let mut key = trade.row.0.clone();
        key.3 = activity::fill_id(&key).to_owned();
        pending.retain(|k| k != &key);
        self.capture_resolved(book, py, (*version, std::mem::take(pending)));
        let fact = book.booked_trade(&key);
        self.capture(py, changed.as_ref(), |c| {
            c.trade(fact.as_ref().unwrap_or(&trade.row), paired)
        });
    }

    pub(crate) fn capture_cash(&self, py: Python<'_>, cash: (f64, f64), revision: u64) {
        self.capture(py, None, |c| c.cash(cash, revision));
    }
    pub(crate) fn capture_wallet(&self, py: Python<'_>, positions: &[WalletRow], updates: &[(String, f64)]) {
        self.capture(py, None, |c| c.wallet(positions.iter(), updates));
    }
    fn capture(
        &self,
        py: Python<'_>,
        paired: Option<&PyOrder>,
        build: impl FnOnce(&mut Snapshot<'_>) -> Option<Input>,
    ) {
        if self.failed.load(Ordering::Relaxed) {
            return;
        }
        let Ok(mut capture) = self.handle.try_borrow_mut(py) else {
            self.failed.store(true, Ordering::Relaxed);
            return;
        };
        if capture.deliver(py, paired, build).is_none() {
            self.failed.store(true, Ordering::Relaxed);
            if let Some(queue) = capture.queue.as_mut() {
                queue.abort();
            }
        }
    }
}
impl Capture {
    fn deliver(
        &mut self,
        py: Python<'_>,
        paired: Option<&PyOrder>,
        build: impl FnOnce(&mut Snapshot<'_>) -> Option<Input>,
    ) -> Option<()> {
        let queue = self.queue.as_mut()?;
        if queue.stopped() {
            return None;
        }
        let time = match &self.clock {
            Some(clock) => clock.call0(py).and_then(|v| v.extract::<u64>(py)).ok()?,
            None if crate::runtime::clock::installed().is_some()=>crate::runtime::clock::installed()?.time_us().try_into().ok()?,
            None => SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .ok()?
                .as_micros()
                .try_into()
                .ok()?,
        };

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
