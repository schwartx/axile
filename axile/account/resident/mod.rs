//! Account-scoped subscribers. No plugin call, broker request or checkpoint I/O
//! runs under the mailbox lock. Direct orders use the shared trading API and broker.
mod account;
mod host;
mod plugin;
mod portfolio;
mod recovery;
mod trading;
pub(super) use host::validate_config;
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
    Strategy,
    Enhancement,
}

fn account_ready(book: &axile_accounting::resident::Resident) -> bool {
    book.positions_trusted()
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
#[derive(Clone, Debug)]
pub struct Spec {
    pub id: String,
    pub symbol: String,
    pub role: Role,
    pub capacity: usize,
    pub quote_timeout_us: i64,
    pub callback_timeout_us: i64,
}

impl Spec {
    // Role 决定实例范围。空字符串只用于存储及插件协议。
    pub(in crate::runtime) fn contract(&self) -> Option<&str> {
        (self.role != Role::Strategy).then_some(self.symbol.as_str())
    }
    fn accepts(&self, symbol: &str) -> bool {
        self.contract().is_none_or(|k| k == symbol)
    }

    pub fn new(id: impl Into<String>, symbol: impl Into<String>, role: Role) -> Self {
        Self {
            id: id.into(),
            symbol: symbol.into(),
            role,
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
        position: Option<PositionQuantities>,
        positions: BTreeMap<String, PositionQuantities>,
        open: Vec<OrderRow>,
        checkpoint: Arc<Checkpoint>,
    },
    Connection(bool),
    Quote(Arc<PriceData>),
    Order(Arc<OrderRow>),
    Fill(Arc<TradeRow>),
    Position(Option<(String, PositionQuantities)>),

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
    Stale(String),
    Paused,
    Resumed,
}

impl Event {
    fn symbol(&self) -> Option<&String> {
        match self {
            Self::Quote(q) => Some(&q.row.0),
            Self::Order(o) => Some(&o.key.0),
            Self::Fill(f) => Some(&f.0 .0),
            Self::Position(Some((k, _))) | Self::Stale(k) => Some(k),
            _ => None,
        }
    }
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
        let symbol = self
            .target
            .as_deref()
            .or_else(|| slot.spec.contract())
            .ok_or_else(|| Error::invalid("交易请求缺少合约"))?;
        self.check(symbol, false)?;
        tokio::select! {
            _ = wait => (),
            _ = revoked => (),
            _ = slot.clock.wait_until(self.expires_us.unwrap_or_default()), if self.expires_us.is_some() => (),
        }
        self.check(symbol, false)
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
            || !slot.spec.accepts(symbol)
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

pub(super) struct Runtime {
    account: i64,
    ledger: super::Ledger,
    clock: Arc<Clock>,
    pub(super) gate: tokio::sync::RwLock<()>,
    instances: Mutex<BTreeMap<String, host::Entry>>,
    waiting: Mutex<BTreeMap<String, String>>,
    pub(super) orders: std::sync::atomic::AtomicBool,
    closed: std::sync::atomic::AtomicBool,
    wake: Arc<Notify>,
    pub(super) revision: AtomicU64,
    dirty: Arc<Notify>,
}

impl Runtime {
    pub(super) fn for_account(clock: Arc<Clock>, account: i64, ledger: super::Ledger) -> Self {
        Self {
            clock,
            account,
            ledger,
            gate: Default::default(),
            waiting: Default::default(),
            orders: Default::default(),
            closed: Default::default(),
            revision: AtomicU64::new(0),
            instances: Mutex::default(),
            wake: Arc::default(),
            dirty: Arc::default(),
        }
    }

    /// Start disarmed. Only an authoritative snapshot can release this barrier.
    fn start(
        &self,
        spec: Spec,
        saved: Option<Checkpoint>,
        plugin: impl Plugin,
    ) -> Result<Arc<Slot>> {
        static GENERATION: AtomicU64 = AtomicU64::new(1);
        if spec.id.trim().is_empty()
            || spec.id.len() > 128
            || match spec.contract() {
                None => !spec.symbol.is_empty(),
                Some(k) => k.trim().is_empty() || k.len() > 1024,
            }
            || !(4..=65536).contains(&spec.capacity)
            || spec.callback_timeout_us <= 0
            || spec.quote_timeout_us <= 0
        {
            return Err(Error::invalid("常驻实例配置无效"));
        }
        let account = Some(self.account);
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
        if self.closed.load(Ordering::Acquire) {
            return Err(Error::busy("账户正在关闭"));
        }
        let slot = Arc::new(Slot {
            ledger: self.ledger.clone(),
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
        Ok(slot)
    }

    fn slots(&self) -> Vec<Arc<Slot>> {
        self.instances
            .lock()
            .unwrap()
            .values()
            .filter_map(|e| e.slot.clone())
            .collect()
    }

    pub fn symbols(&self) -> Vec<String> {
        self.slots().into_iter().flat_map(|s| s.symbols()).collect()
    }

    pub(super) fn subscription_result(&self, result: &Result<()>) {
        for slot in self.slots() {
            slot.subscription_error(result.as_ref().err().map(|e| e.message.as_str()));
        }
    }

    pub(super) fn market_lost(&self) {
        if self.slots().iter().any(|s| s.health().subscribed) {
            self.disconnect();
        }
    }

    // Snapshot the consumers before accepting a push; late subscribers must
    // not receive an earlier signal. Never hold the registry across dispatch.
    pub(in crate::runtime) fn quote_sink(
        &self,
        symbol: &str,
    ) -> Option<impl FnOnce(Arc<PriceData>)> {
        let targets: Vec<_> = self
            .slots()
            .into_iter()
            .filter(|slot| slot.listens(symbol))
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
        self.closed.store(true, Ordering::Release);
        self.disarm();
        self.wake.notify_one();
    }

    /// Keep the market subscription and its revision. Only the account
    /// snapshot needs to be rebuilt, independently of UI or execution work.
    pub(in crate::runtime) fn invalidate_where(&self, affected: impl Fn(&Spec) -> bool) {
        for slot in self.slots() {
            if affected(&slot.spec) {
                slot.invalidate(None);
            }
        }
    }

    pub(in crate::runtime) fn invalidate_contract(&self, symbol: &str, cutoff: i64) {
        for slot in self.slots() {
            if slot.spec.role == Role::Strategy {
                slot.withdraw(symbol, cutoff);
            } else if slot.spec.symbol == symbol {
                slot.invalidate(Some(cutoff));
            }
        }
        self.refresh();
    }

    pub fn disconnect(&self) {
        let entries = self.instances.lock().unwrap();
        self.revision.fetch_add(1, Ordering::AcqRel);
        for s in entries.values().filter_map(|e| e.slot.as_ref()) {
            s.disconnect();
        }
        // 最后一个实例退出后，保护组或执行仍可能持有同一份订阅。
        self.refresh();
    }

    pub(in crate::runtime) fn begin_report(
        &self,
        book: &mut axile_accounting::resident::Resident,
        symbol: Option<&str>,
    ) -> Option<Report> {
        let recipients: Vec<_> = self.slots().into_iter().filter(|s| s.live()).collect();
        if recipients.is_empty() {
            return None;
        }
        // 有待关联成交时，一笔委托也可能使其他合约的成交入账。
        let symbol = symbol.filter(|_| book.pending_fill_keys().next().is_none());
        let mut before = BTreeMap::new();
        if let Some(k) = symbol {
            if recipients.iter().any(|s| s.spec.accepts(k)) {
                before.insert(k.to_owned(), book.reconciled_position(k));
            }
        } else if recipients.iter().any(|s| s.spec.contract().is_none()) {
            for k in book.symbols() {
                before.insert(k.to_owned(), book.reconciled_position(k));
            }
        } else {
            for s in &recipients {
                before.insert(
                    s.spec.symbol.clone(),
                    book.reconciled_position(&s.spec.symbol),
                );
            }
        }
        Some(Report {
            recipients,
            before,
            full: symbol.is_none(),
            since: book.begin_events(),
        })
    }

    /// Input for validated pushes or recorded events. Snapshots never enter here.
    pub fn publish(&self, symbol: &str, event: Event) {
        if event.symbol().is_none_or(|k| k == symbol) {
            dispatch(&self.slots(), symbol, &event);
        }
    }

    fn poll(&self) -> Option<i64> {
        let now = self.clock.time_us();
        self.slots().iter().filter_map(|s| s.poll(now)).min()
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn dispatch(slots: &[Arc<Slot>], symbol: &str, event: &Event) {
    for slot in slots.iter().filter(|s| s.spec.accepts(symbol)) {
        slot.push(event.clone());
    }
}

// 持仓差异只在同一次账本事务中存在。平完后消失的合约也要交付零仓。
pub(in crate::runtime) struct Report {
    recipients: Vec<Arc<Slot>>,
    before: BTreeMap<String, Option<PositionQuantities>>,
    full: bool,
    since: usize,
}

impl Report {
    pub(in crate::runtime) fn finish(self, book: &mut axile_accounting::resident::Resident) {
        let Self {
            recipients,
            mut before,
            full,
            since,
        } = self;
        let (orders, fills) = book.finish_events(since);
        if !book.positions_trusted() {
            for s in &recipients {
                s.invalidate(None);
            }
        }
        if let Some(strategy) = recipients.iter().find(|s| s.spec.role == Role::Strategy) {
            if !account_ready(book) {
                strategy.invalidate(None);
            }
            if full {
                for symbol in book
                    .symbols()
                    .into_iter()
                    .chain(orders.iter().map(|o| o.key.0.as_str()))
                    .chain(fills.iter().map(|f| f.0 .0.as_str()))
                {
                    before
                        .entry(symbol.into())
                        .or_insert(Some(Default::default()));
                }
            }
        }
        let mut changes = Vec::new();
        for (symbol, old) in before {
            match book.reconciled_position(&symbol) {
                None => dispatch(&recipients, &symbol, &Event::Position(None)),
                Some(p) if Some(p) != old => changes.push((symbol, p)),
                _ => (),
            }
        }
        let orders = orders.into_iter().map(|o| Event::Order(Arc::new(o)));
        let fills = fills.into_iter().map(|f| Event::Fill(Arc::new(f)));
        let positions = changes.into_iter().map(|v| Event::Position(Some(v)));
        for event in orders.chain(fills).chain(positions) {
            if let Some(symbol) = event.symbol() {
                dispatch(&recipients, symbol, &event);
            }
        }
    }
}
