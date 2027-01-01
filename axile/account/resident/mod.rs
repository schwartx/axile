//! Account-scoped subscribers. No plugin call, broker request or checkpoint I/O
//! runs under the mailbox lock. Direct orders use the shared trading API and broker.
mod account;
mod host;
mod plugin;
mod portfolio;
mod recovery;
mod trading;
pub(super) use host::{validate_config, Host};
mod recording;
mod slot;
pub use super::timing::Timer;

use super::{clock::Clock, price::PriceData, Account, Error, Result};
use axile_accounting::{
    activity::{OrderRow, TradeRow},
    resident::PositionQuantities,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use slot::{Slot, State};
use std::{
    collections::{BTreeMap, VecDeque},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Condvar, Mutex, Weak,
    },
};
use tokio::sync::Notify;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum Role {
    #[default]
    Observer,
    Strategy,
    Enhancement,
    Protection,
}

fn account_ready(book: &axile_accounting::resident::Resident) -> bool {
    book.complete()
        && book.error().is_none()
        && book.readable(None)
        && book.unknown.is_empty()
        && book.pending_fill_keys().next().is_none()
        && book.session.unconfirmed_orders(None).next().is_none()
}

fn account_positions(
    book: &axile_accounting::resident::Resident,
) -> Option<BTreeMap<String, PositionQuantities>> {
    if !account_ready(book) {
        return None;
    }
    book.symbols()
        .into_iter()
        .map(|k| book.reconciled_position(k).map(|p| (k.to_owned(), p)))
        .collect()
}

fn valid_symbol(s: &str) -> bool {
    !s.is_empty() && s.len() <= 128 && !s.contains([':', '\0']) && !s.contains(char::is_whitespace)
}
impl Role {
    fn decides(self) -> bool {
        matches!(self, Self::Strategy | Self::Enhancement)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Quotes {
    Every,
    Latest,
}

#[derive(Clone, Debug)]
pub struct Spec {
    pub id: String,
    pub symbol: String,
    pub role: Role,
    pub quotes: Quotes,
    pub capacity: usize,
    pub quote_timeout_us: i64,
    pub callback_timeout_us: i64,
}

impl Spec {
    pub fn new(id: impl Into<String>, symbol: impl Into<String>, role: Role) -> Self {
        Self {
            id: id.into(),
            symbol: symbol.into(),
            role,
            quotes: Quotes::Every,
            capacity: 1024,
            quote_timeout_us: 30_000_000,
            callback_timeout_us: 5_000_000,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Reconciling,
    Running,
    Paused,
    Failed,
    Stopped,
}

#[derive(Clone, Debug, Serialize)]
pub struct Health {
    pub generation: u64,
    pub phase: Phase,
    pub depth: usize,
    pub peak: usize,
    pub coalesced: u64,
    pub last_quote_us: Option<i64>,
    pub subscribed: bool,
    pub subscriptions: Vec<String>,
    pub reconciled: bool,
    pub fresh: bool,
    pub processed: u64,
    pub fault: Option<String>,
    pub subscription_error: Option<String>,
}

impl Checkpoint {
    fn expire_through(&mut self, cutoff_us: i64) {
        for timer in self.timers.values_mut().filter(|t| t.due_us <= cutoff_us) {
            timer.expires_us = Some(timer.due_us);
        }
    }
}

/// The payload and sequence describe the last committed input. A timer whose
/// callback has started is disarmed for recovery until the callback commits.
/// Restore only for the same account, plugin and symbol after reconciling.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Checkpoint {
    pub account: Option<i64>,
    pub role: Role,
    pub day: String,
    pub id: String,
    pub symbol: String,
    pub processed: u64,
    #[serde(default)]
    pub paused: bool,
    pub payload: Value,
    pub timers: BTreeMap<String, Timer>,
    // 跟随授权单独持久化，插件检查点不能覆盖条件单提交的截止时间。
    #[serde(skip)]
    pub timer_cutoffs: BTreeMap<String, i64>,
}

#[derive(Clone)]
pub enum Event {
    Reconciled {
        day: String,
        position: PositionQuantities,
        positions: BTreeMap<String, PositionQuantities>,
        open: Vec<OrderRow>,
        checkpoint: Arc<Checkpoint>,
    },
    Connection(bool),
    Quote(Arc<PriceData>),
    Order(Arc<OrderRow>),
    Fill(Arc<TradeRow>),
    Position(Option<PositionQuantities>),
    Holding(String, PositionQuantities),
    QuoteExpired(String),
    Target {
        execution: String,
        initial: f64,
        target: f64,
    },
    Outcome {
        execution: String,
        status: String,
    },
    Receipt {
        request_id: u64,
        result: Value,
    },
    Timer {
        key: String,
        due_us: i64,
        expired: bool,
    },
    Stale,
    Paused,
    Resumed,
}

#[derive(Clone)]
pub struct Delivery {
    pub sequence: u64,
    pub time_us: i64,
    pub event: Event,
}

/// A plugin lives on one dedicated thread. Language adapters own their state.
pub trait Plugin: Send + 'static {
    fn on_event(&mut self, input: &Delivery, context: &mut Context) -> Result<()>;
    fn persist(&mut self, _checkpoint: &Checkpoint, _generation: u64) -> Result<()> {
        Ok(())
    }
    fn on_stop(&mut self) {}
}

/// Only the host can couple this revocable authority to an existing TradingApi.
/// It cannot be used to obtain a broker, another symbol or a different account.
#[derive(Clone)]
pub struct Permit {
    slot: Weak<Slot>,
    epoch: u64,
    sequence: u64,
    due_us: Option<i64>,
    target: Option<String>,
    expires_us: Option<i64>,
}

impl Permit {
    pub fn check(&self, symbol: &str, opening: bool) -> Result<()> {
        self.with_authority(symbol, opening, || Ok(()))
    }

    // 先订阅撤权，再核对当前代次。撤权或信号到期时，即使额度一直未释放也能退队。
    pub(in crate::runtime) async fn wait_for_quota(
        &self,
        wait: impl std::future::Future<Output = ()>,
    ) -> Result<()> {
        let slot = self
            .slot
            .upgrade()
            .ok_or_else(|| Error::unavailable("常驻实例已退出"))?;
        let revoked = slot.revoked.notified();
        self.check(self.target.as_deref().unwrap_or(&slot.spec.symbol), false)?;
        tokio::select! {
            _ = wait => (),
            _ = revoked => (),
            _ = slot.clock.wait_until(self.expires_us.unwrap_or_default()), if self.expires_us.is_some() => (),
        }
        self.check(self.target.as_deref().unwrap_or(&slot.spec.symbol), false)
    }

    // Serialize the driver's local transition with revocation. No broker I/O here.
    pub(in crate::runtime) fn with_authority(
        &self,
        symbol: &str,
        opening: bool,
        commit: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        let slot = self
            .slot
            .upgrade()
            .ok_or_else(|| Error::unavailable("常驻实例已退出"))?;
        if symbol.is_empty()
            || self.target.as_ref().is_some_and(|t| t != symbol)
            || (!slot.spec.symbol.is_empty() && slot.spec.symbol != symbol)
            || slot.spec.role == Role::Observer
            || (opening && slot.spec.role == Role::Protection)
        {
            return Err(Error::invalid("常驻实例未获该合约或方向的权限"));
        }
        let s = slot.state.lock().unwrap();
        let now = slot.clock.time_us();
        if self.expires_us.is_some_and(|end| now >= end)
            || !s.authorized(now, self, symbol, opening)
        {
            return Err(Error::unavailable("常驻授权已撤回或行情未恢复"));
        }
        commit()
    }
}

pub struct Context {
    delivery_epoch: u64,
    permit: Permit,
    slot: Arc<Slot>,
    timers: BTreeMap<String, Option<Timer>>,
    checkpoint: Option<Value>,
}

impl Context {
    pub fn permit(&self) -> Permit {
        self.permit.clone()
    }
    pub fn now_us(&self) -> i64 {
        self.slot.clock.time_us()
    }
    pub fn set_timer(&mut self, key: impl Into<String>, timer: Timer) -> Result<()> {
        let key = key.into();
        if key.is_empty() || key.len() > 128 {
            return Err(Error::invalid("计时器标识无效"));
        }
        self.timers
            .insert(key, Some(Timer::at(timer.due_us, timer.expires_us)?));
        Ok(())
    }
    pub fn cancel_timer(&mut self, key: impl Into<String>) {
        self.timers.insert(key.into(), None);
    }
    pub fn checkpoint(&mut self, payload: Value) {
        self.checkpoint = Some(payload);
    }
}

#[derive(Clone)]
pub struct Handle(Arc<Slot>);

impl Handle {
    pub fn health(&self) -> Health {
        self.0.health()
    }
    pub fn checkpoint(&self) -> Arc<Checkpoint> {
        self.0.state.lock().unwrap().checkpoint.clone()
    }
    pub fn pause(&self) -> Result<()> {
        self.0.pause(true)
    }
    pub fn resume(&self) -> Result<()> {
        self.0.pause(false)
    }
    pub fn stop(&self) {
        self.0.stop();
    }
}

#[derive(Default)]
struct Registry {
    slots: BTreeMap<String, Arc<Slot>>,
    closed: bool,
}

pub struct Runtime {
    binding: Option<(i64, super::Ledger)>,
    clock: Arc<Clock>,
    registry: Mutex<Registry>,
    wake: Arc<Notify>,
    revision: AtomicU64,
    subscriptions: Mutex<account::Subscriptions>,
    dirty: Arc<Notify>,
}

impl Runtime {
    pub fn new(clock: Arc<Clock>) -> Self {
        Self {
            clock,
            binding: None,
            revision: AtomicU64::new(0),
            registry: Mutex::default(),
            wake: Arc::default(),
            subscriptions: Mutex::default(),
            dirty: Arc::default(),
        }
    }

    pub(super) fn for_account(clock: Arc<Clock>, account: i64, ledger: super::Ledger) -> Self {
        let mut runtime = Self::new(clock);
        runtime.binding = Some((account, ledger));
        runtime
    }

    /// Start disarmed. Only an authoritative snapshot can release this barrier.
    pub fn start(
        &self,
        spec: Spec,
        saved: Option<Checkpoint>,
        plugin: impl Plugin,
    ) -> Result<Handle> {
        static GENERATION: AtomicU64 = AtomicU64::new(1);
        if spec.id.trim().is_empty()
            || spec.id.len() > 128
            || (spec.symbol.trim().is_empty()
                && !(spec.role == Role::Strategy && spec.symbol.is_empty()))
            || spec.symbol.len() > 1024
            || !(4..=65536).contains(&spec.capacity)
            || spec.callback_timeout_us <= 0
            || spec.quote_timeout_us <= 0
            || spec.role == Role::Protection && spec.quotes != Quotes::Every
        {
            return Err(Error::invalid("常驻实例配置无效，保护实例需要逐帧行情"));
        }
        let account = self.binding.as_ref().map(|b| b.0);
        let checkpoint = saved.unwrap_or_else(|| Checkpoint {
            account,
            role: spec.role,
            id: spec.id.clone(),
            symbol: spec.symbol.clone(),
            ..Default::default()
        });
        if checkpoint.account != account
            || checkpoint.role != spec.role
            || checkpoint.id != spec.id
            || checkpoint.symbol != spec.symbol
            || checkpoint.timers.len() > spec.capacity
            || checkpoint.processed == u64::MAX
        {
            return Err(Error::invalid("常驻检查点不属于当前插件或合约"));
        }
        for (key, timer) in &checkpoint.timers {
            if key.is_empty() || key.len() > 128 {
                return Err(Error::invalid("检查点计时器无效"));
            }
            Timer::at(timer.due_us, timer.expires_us)?;
        }
        self.reap();
        let mut registry = self.registry.lock().unwrap();
        if registry.closed || registry.slots.get(&spec.id).is_some_and(|s| s.live()) {
            return Err(Error::busy("实例已存在或账户正在关闭"));
        }
        if spec.role.decides()
            && registry.slots.values().any(|s| {
                s.live()
                    && (s.spec.symbol == spec.symbol
                        || s.spec.symbol.is_empty()
                        || spec.symbol.is_empty())
                    && s.spec.role.decides()
            })
        {
            return Err(Error::busy("同一合约仅可授权一个决策实例"));
        }
        let slot = Arc::new(Slot {
            ledger: self.binding.as_ref().map(|b| b.1.clone()),
            state: Mutex::new(State::new(checkpoint, &spec)),
            spec,
            generation: GENERATION.fetch_add(1, Ordering::Relaxed),
            clock: self.clock.clone(),
            ready: Condvar::new(),
            revoked: Notify::new(),
            wake: self.wake.clone(),
            dirty: self.dirty.clone(),
        });
        let worker = slot.clone();
        std::thread::Builder::new()
            .name(format!("resident-{}", slot.generation))
            .spawn(move || worker.run(plugin))
            .map_err(|e| Error::internal(e.to_string()))?;
        let previous = registry.slots.insert(slot.spec.id.clone(), slot.clone());
        drop(registry);
        if let Some(previous) = previous {
            previous.report_failure();
        }
        self.dirty.notify_one();
        Ok(Handle(slot))
    }

    // The registry owns live slots. Handles can still inspect a retired
    // generation without retaining it on the account's dispatch path.
    fn reap(&self) {
        let retired = self
            .registry
            .lock()
            .unwrap()
            .slots
            .extract_if(.., |_, slot| !slot.live())
            .map(|(_, slot)| slot)
            .collect::<Vec<_>>();
        for slot in retired {
            slot.report_failure();
        }
    }

    fn slots(&self) -> Vec<Arc<Slot>> {
        if self.binding.is_none() {
            // Standalone runtimes have no account maintenance task.
            self.reap();
        }
        self.registry
            .lock()
            .unwrap()
            .slots
            .values()
            .cloned()
            .collect()
    }

    pub fn health(&self) -> BTreeMap<String, Health> {
        self.slots()
            .into_iter()
            .map(|s| (s.spec.id.clone(), s.health()))
            .collect()
    }

    pub fn symbols(&self) -> Vec<String> {
        let mut symbols: Vec<_> = self
            .slots()
            .into_iter()
            .filter(|s| s.live())
            .flat_map(|s| s.symbols())
            .collect();
        symbols.sort();
        symbols.dedup();
        symbols
    }

    // Snapshot the consumers before accepting a push; late subscribers must
    // not receive an earlier signal. Never hold the registry across dispatch.
    pub(in crate::runtime) fn quote_sink(
        &self,
        symbol: &str,
    ) -> Option<impl FnOnce(Arc<PriceData>)> {
        let targets: Vec<_> = self
            .registry
            .lock()
            .unwrap()
            .slots
            .values()
            .filter(|slot| slot.listens(symbol))
            .cloned()
            .collect();
        (!targets.is_empty()).then(|| {
            move |q: Arc<PriceData>| {
                for slot in targets {
                    slot.push(Event::Quote(q.clone()));
                }
            }
        })
    }

    pub fn shutdown(&self) {
        let mut registry = self.registry.lock().unwrap();
        registry.closed = true;
        for s in registry.slots.values() {
            s.stop();
        }
        self.wake.notify_one();
    }

    /// Keep the market subscription and its revision. Only the account
    /// snapshot needs to be rebuilt, independently of UI or execution work.
    pub(in crate::runtime) fn invalidate(&self) {
        let registry = self.registry.lock().unwrap();
        for slot in registry.slots.values() {
            slot.invalidate(None);
        }
    }

    pub(in crate::runtime) fn invalidate_contract(&self, symbol: &str, cutoff: i64) {
        for slot in self.registry.lock().unwrap().slots.values() {
            if slot.spec.symbol.is_empty() {
                slot.withdraw(symbol, cutoff);
            } else if slot.spec.role.decides() && slot.spec.symbol == symbol {
                slot.invalidate(Some(cutoff));
            }
        }
        self.refresh();
    }

    pub(in crate::runtime) fn invalidate_decisions(&self, affected: impl Fn(&str) -> bool) {
        let registry = self.registry.lock().unwrap();
        for slot in registry.slots.values() {
            if slot.spec.role.decides() && affected(&slot.spec.symbol) {
                slot.invalidate(None);
                self.refresh();
            }
        }
    }

    pub fn disconnect(&self) {
        let registry = self.registry.lock().unwrap();
        self.revision.fetch_add(1, Ordering::AcqRel);
        for s in registry.slots.values() {
            s.disconnect();
        }
        // 最后一个实例退出后，保护组或执行仍可能持有同一份订阅。
        self.refresh();
    }

    pub fn reconcile(
        &self,
        symbol: &str,
        day: &str,
        position: PositionQuantities,
        open: &[OrderRow],
    ) {
        for s in self.slots().iter().filter(|s| s.spec.symbol == symbol) {
            s.reconcile(day, position, open);
        }
    }

    pub(in crate::runtime) fn begin_report(
        &self,
        book: &mut axile_accounting::resident::Resident,
    ) -> Option<Report> {
        let mut recipients = BTreeMap::<String, Vec<Arc<Slot>>>::new();
        for slot in self
            .registry
            .lock()
            .unwrap()
            .slots
            .values()
            .filter(|s| s.live())
        {
            recipients
                .entry(slot.spec.symbol.clone())
                .or_default()
                .push(slot.clone());
        }
        (!recipients.is_empty()).then(|| Report {
            recipients,
            since: book.begin_events(),
        })
    }

    /// Input for validated pushes or recorded events. Snapshots never enter here.
    pub fn publish(&self, symbol: &str, event: Event) {
        if matches!(event,Event::Quote(ref q) if q.row.0!=symbol)
            || matches!(event,Event::Order(ref o) if o.key.0!=symbol)
            || matches!(event,Event::Fill(ref f) if f.0.0!=symbol)
        {
            return;
        }
        for s in self
            .slots()
            .iter()
            .filter(|s| s.spec.symbol == symbol || s.spec.symbol.is_empty())
        {
            match event {
                Event::Position(Some(p)) if s.spec.symbol.is_empty() => {
                    s.push(Event::Holding(symbol.into(), p))
                }
                _ => s.push(event.clone()),
            }
        }
    }

    /// Virtual-clock users can explicitly pump after each external clock advance.
    pub fn poll(&self) -> Option<i64> {
        let now = self.clock.time_us();
        self.slots().iter().filter_map(|s| s.poll(now)).min()
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        self.shutdown();
    }
}

// One ledger transaction, one fixed set of consumers and one position per symbol.
pub(in crate::runtime) struct Report {
    recipients: BTreeMap<String, Vec<Arc<Slot>>>,
    since: usize,
}

impl Report {
    pub(in crate::runtime) fn finish(self, book: &mut axile_accounting::resident::Resident) {
        let Self { recipients, since } = self;
        let (orders, fills) = book.finish_events(since);
        let account = recipients.get("");
        let publish = |symbol: &str, event: Event| {
            if let Some(targets) = account {
                for slot in targets {
                    match event {
                        Event::Position(Some(p)) => slot.push(Event::Holding(symbol.into(), p)),
                        _ => slot.push(event.clone()),
                    }
                }
            }
            if let Some(targets) = recipients.get(symbol) {
                for slot in targets {
                    slot.push(event.clone());
                }
            }
        };
        // 撤权先于订单和成交，已核清的持仓最后交付。每个合约只向账本求值一次。
        let mut positions = Vec::with_capacity(recipients.len());
        let mut symbols: std::collections::BTreeSet<_> = recipients
            .keys()
            .filter(|k| !k.is_empty())
            .cloned()
            .collect();
        if let Some(slots) = account {
            symbols.extend(book.symbols().into_iter().map(str::to_owned));
            symbols.extend(orders.iter().map(|o| o.key.0.clone()));
            symbols.extend(fills.iter().map(|f| f.0 .0.clone()));
            symbols.extend(slots.iter().flat_map(|s| s.held()));
            if !account_ready(book) {
                for slot in slots {
                    slot.invalidate(None);
                }
            }
        }
        for symbol in &symbols {
            if let Some(position) = book.reconciled_position(symbol) {
                positions.push((symbol, position));
            } else {
                publish(symbol, Event::Position(None));
            }
        }
        for row in orders {
            let row = Arc::new(row);
            publish(&row.key.0, Event::Order(row.clone()));
        }
        for row in fills {
            let row = Arc::new(row);
            publish(&row.0 .0, Event::Fill(row.clone()));
        }
        for (symbol, position) in positions {
            publish(symbol, Event::Position(Some(position)));
        }
    }
}
