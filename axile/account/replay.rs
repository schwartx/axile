//! Bind the account capture to the same FIFO as executor events. Never
//! serialize broker payloads, diagnostic strings or credentials from ledger rows.
use super::{clock::Clock, ledger::OrderData};
use axile_accounting::{activity, WalletRow};
use axile_accounting::{
    resident::{Key, Resident},
    session::FillKey,
};
use axile_replay::ReplayResult;
use axile_replay::{Drain, RawWriter, Recorder, ReplayError};
use serde::Serialize;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex, MutexGuard};
mod account;
mod input;
pub(crate) use account::Replay;
use input::{Fact, Input, Snapshot};
pub type Shared = Arc<Mutex<Stream>>;

pub struct Stream {
    queue: Option<Recorder<Box<Fact>>>,
    drain: Option<Drain>,
    failed: bool,
    policy: axile_replay::CapturePolicy,
}

impl Stream {
    pub fn new() -> Shared {
        Arc::new(Mutex::new(Self {
            queue: Some(Recorder::new()),
            drain: None,
            failed: false,
            policy: Default::default(),
        }))
    }
    pub fn start(&mut self, writer: RawWriter) -> ReplayResult<()> {
        self.drain = Some(self.queue()?.start(writer)?);
        Ok(())
    }
    fn end(&mut self, symbols: Vec<String>, time: u64) -> ReplayResult<()> {
        self.policy.end(symbols, time)?;
        self.queue()?.seal()
    }
    pub fn poll(&mut self, time: u64) -> ReplayResult<()> {
        if self.failed || self.drain.as_ref().is_some_and(Drain::stopped) {
            return Err(stopped());
        }
        self.queue()?.poll(time)?;
        if self.policy.expire(time) {
            self.queue()?.seal()?;
        }
        Ok(())
    }
    pub fn finish(stream: &Shared, abort: bool) -> ReplayResult<()> {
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

pub fn stopped() -> ReplayError {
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

pub type Cursor = (u64, Vec<FillKey>);

#[derive(Clone)]
pub struct Binding {
    pub stream: Shared,
    clock: Arc<Clock>,
}

impl Binding {
    pub fn new(stream: Shared, clock: Arc<Clock>) -> Self {
        Self { stream, clock }
    }

    pub(crate) fn seed(&self, book: &Resident) {
        self.capture_assets(book);
        for row in book.pending(None) {
            self.capture_order(book, &row.key, None, "report");
        }
    }

    fn timed(&self) -> Option<(MutexGuard<'_, Stream>, u64)> {
        // 行情、成交和轮询按同一把锁的顺序取时，不能先取时再排队。
        let mut stream = self.stream.lock().unwrap();
        let Ok(time) = self.clock.time_us().try_into() else {
            stream.failed = true;
            return None;
        };
        Some((stream, time))
    }

    pub(crate) fn quote(&self, q: &crate::runtime::price::PriceData) {
        self.observe(&format!("/quote/{}", q.row.0), |time| input::quote(q, time));
    }
    pub fn capture_invalidated(&self, keys: &[axile_accounting::resident::Key]) {
        for key in keys {
            self.capture(|c| c.missing(key));
        }
    }
    pub(crate) fn observe(&self, topic: &str, data: impl FnOnce(i64) -> Option<Value>) {
        let Some((mut stream, now)) = self.timed() else {
            return;
        };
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
    pub fn capture_assets(&self, book: &Resident) {
        if let Ok(view) = book.read_assets(None, book.execution()) {
            self.capture_basis(&super::ledger::snapshot::own_assets(view));
        }
    }
    pub fn capture_basis(&self, basis: &axile_accounting::assets::BasisRow) {
        self.capture(|c| c.assets(basis));
    }
    pub(crate) fn cursor(&self, book: &Resident) -> Cursor {
        (
            book.order_version(),
            book.pending_fill_keys().cloned().collect(),
        )
    }

    pub fn capture_order(
        &self,
        book: &Resident,
        key: &Key,
        original: Option<&OrderData>,
        phase: &'static str,
    ) {
        self.capture(|c| c.order(book, key, original, phase));
    }

    pub(crate) fn capture_resolved(&self, book: &Resident, (_, keys): Cursor) {
        for key in keys {
            if let Some(row) = book.booked_trade(&key) {
                self.capture(|c| c.trade(book, &row, None));
            }
        }
    }

    pub fn capture_fill(
        &self,
        book: &Resident,
        trade: &activity::TradeRow,
        paired: Option<&Key>,
        original: Option<&OrderData>,
        delivered: bool,
        (version, pending): &mut Cursor,
    ) {
        let changed = paired.filter(|_| book.order_version() != *version);
        if !delivered {
            if let Some(key) = changed {
                self.capture_order(book, key, original, "report");
            }
            return;
        }
        let mut key = trade.0.clone();
        key.3 = activity::fill_id(&key).to_owned();
        pending.retain(|k| k != &key);
        self.capture_resolved(book, (*version, std::mem::take(pending)));
        let fact = book.booked_trade(&key);
        self.capture(|c| {
            if let Some(key) = changed {
                c.paired = Some(c.order(book, key, original, "report")?);
            }
            c.trade(book, fact.as_ref().unwrap_or(trade), original)
        });
    }

    pub(crate) fn capture_cash(&self, cash: (f64, f64), revision: u64) {
        self.capture(|c| c.cash(cash, revision));
    }
    pub(crate) fn capture_wallet(&self, positions: &[WalletRow], updates: &[(String, f64)]) {
        self.capture(|c| c.wallet(positions.iter(), updates));
    }
    fn capture(&self, build: impl FnOnce(&mut Snapshot<'_>) -> Option<Input>) {
        let Some((mut capture, time)) = self.timed() else {
            return;
        };
        if capture.failed {
            return;
        }
        if capture.deliver(time, build).is_none() {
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
            paired: None,
        };
        let input = build(&mut snapshot)?;
        if let Some(order) = snapshot.paired {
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
