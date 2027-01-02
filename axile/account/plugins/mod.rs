//! Account-scoped subscribers. No plugin call, broker request or checkpoint I/O
//! runs under the inbox lock. Direct orders use the shared trading API and broker.
mod account;
mod execution;
mod host;
mod task;
pub use task::{Host, Task, Yield};
mod inbox;
pub use inbox::{Inbox, Inputs};
mod plugin;
mod portfolio;
mod recovery;
mod trading;
pub(super) use host::validate_config;
mod recording;
mod resident;
pub use super::timing::Timer;

use super::execution::driver::Leg;
use super::{clock::Clock, price::PriceData, Account, Error, Result};
use axile_accounting::{
    activity::{OrderRow, TradeRow},
    engine::TradingApi,
    market::{MarketSchedule, MarketSession},
    resident::PositionQuantities,
};
use resident::Callback;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex, Weak,
    },
};
use tokio::sync::{oneshot, Notify};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum Role {
    #[default]
    Strategy,
    Enhancement,
}

fn valid_symbol(s: &str) -> bool {
    !s.is_empty() && s.len() <= 128 && !s.contains([':', '\0']) && !s.contains(char::is_whitespace)
}

fn check_timer_key(key: &str) -> Result<()> {
    if key.is_empty() || key.len() > 128 {
        return Err(Error::invalid("计时器标识无效"));
    }
    if key.starts_with("__axile_") {
        return Err(Error::invalid("计时器标识由宿主保留"));
    }
    Ok(())
}

const CAPACITY: usize = 1024;
const QUOTE_TIMEOUT_US: i64 = 30_000_000;
const CALLBACK_TIMEOUT_US: i64 = 5_000_000;

impl host::Assignment {
    fn contract(&self) -> Option<&str> {
        self.base.as_ref().map(|_| self.symbol.as_str())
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

/// The payload and sequence describe the last committed input. A timer whose
/// callback has started is disarmed for recovery until the callback commits.
/// Restore only for the same account, plugin and symbol after reconciling.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Checkpoint {
    pub account: Option<i64>,
    pub role: Role,
    pub id: String,
    pub symbol: String,
    pub processed: u64,
    pub payload: Value,
    pub timers: BTreeMap<String, Timer>,
}

pub(in crate::runtime) enum Event {
    Reconciled {
        day: String,
        position: Option<PositionQuantities>,
        positions: BTreeMap<String, PositionQuantities>,
        open: Vec<OrderRow>,
    },
    Connection(bool),
    Quote(Arc<PriceData>),
    Order(Box<OrderRow>),
    Fill(Box<TradeRow>),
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
        // 回执的交易权限和期限来自原始请求，接管后仍交付结果。
        permit: Permit,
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

struct Delivery {
    epoch: u64,
    pub sequence: u64,
    pub time_us: i64,
    pub event: Event,
}

/// Only the host can couple this revocable authority to an existing TradingApi.
/// It cannot be used to obtain a broker, another symbol or a different account.
#[derive(Clone)]
pub struct Permit {
    task: Weak<Task<Callback>>,
    epoch: u64,
    sequence: u64,
    signal_us: i64,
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
        let task = self
            .task
            .upgrade()
            .ok_or_else(|| Error::unavailable("常驻实例已退出"))?;
        let revoked = task.revoked.notified();
        let symbol = self
            .target
            .as_deref()
            .or_else(|| task.api.contract())
            .ok_or_else(|| Error::invalid("交易请求缺少合约"))?;
        self.check(symbol, false)?;
        tokio::select! {
            _ = wait => (),
            _ = revoked => (),
            _ = task.clock.wait_until(self.expires_us.unwrap_or_default()), if self.expires_us.is_some() => (),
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
        let task = self
            .task
            .upgrade()
            .ok_or_else(|| Error::unavailable("常驻实例已退出"))?;
        if self.target.as_ref().is_some_and(|t| t != symbol) || !task.api.accepts(symbol) {
            return Err(Error::invalid("常驻实例未获该合约或方向的权限"));
        }
        let s = task.inbox.lock().unwrap();
        let now = task.clock.time_us();
        if self.expires_us.is_some_and(|end| now >= end)
            || !s.authorized(now, self, symbol, opening)
        {
            return Err(Error::unavailable("常驻授权已撤回或行情未恢复"));
        }
        commit()
    }
}

struct Context {
    permit: Permit,
    task: Arc<Task<Callback>>,
    timers: BTreeMap<String, Option<Timer>>,
    checkpoint: Option<Value>,
}

// 归属在停机、清仓核单期间仍然有效。只有正在运行的实例才参与事件分发。
#[derive(Default)]
struct Registry {
    bindings: BTreeMap<String, host::Entry>,
    tasks: BTreeMap<String, Arc<Leg>>,
}

impl Registry {
    fn task(&self, symbol: &str) -> Option<&Arc<Task<Callback>>> {
        self.bindings.get(symbol)?.task.as_ref()
    }
    fn residents(&self) -> impl Iterator<Item = &Arc<Task<Callback>>> {
        self.bindings.values().filter_map(|e| e.task.as_ref())
    }
    fn listener(&self, symbol: &str) -> Option<Arc<Task<Callback>>> {
        self.task(symbol).or_else(|| self.task("")).cloned()
    }
}

#[derive(Default)]
pub(super) struct Runtime {
    pub(super) gate: tokio::sync::RwLock<()>,
    instances: Mutex<Registry>,
    waiting: Mutex<BTreeMap<String, String>>,
    pub(super) orders: std::sync::atomic::AtomicBool,
    pub(super) active: tokio::sync::watch::Sender<()>,
    pub(super) revision: AtomicU64,
    dirty: Arc<Notify>,
}

impl Account {
    /// 只等待这一代常驻实例退出。暂停和断线撤权后还会继续接收恢复事件。
    pub async fn resident_closed(&self, symbol: &str, generation: u64) {
        let Some(task) = self.plugins.registry().task(symbol).cloned() else {
            return;
        };
        if task.api.owner().instance.get() != generation {
            return;
        }
        loop {
            let revoked = task.revoked.notified();
            if !task.live() {
                return;
            }
            revoked.await;
        }
    }

    /// Start disarmed. Only an authoritative snapshot can release this barrier.
    fn resident_instance(
        &self,
        saved: Option<Checkpoint>,
        plugin: plugin::Adapter,
    ) -> Result<Arc<Task<Callback>>> {
        let assignment = &plugin.assignment;
        let role = if assignment.base.is_some() {
            Role::Enhancement
        } else {
            Role::Strategy
        };
        if assignment.owner.trim().is_empty()
            || assignment.owner.len() > 128
            || match assignment.contract() {
                None => !assignment.symbol.is_empty(),
                Some(k) => k.trim().is_empty() || k.len() > 1024,
            }
        {
            return Err(Error::invalid("常驻实例配置无效"));
        }
        let account = Some(self.account_id);
        let checkpoint = saved.unwrap_or_else(|| Checkpoint {
            account,
            role,
            id: assignment.owner.clone(),
            symbol: assignment.symbol.clone(),
            ..Default::default()
        });
        if checkpoint.account != account
            || checkpoint.role != role
            || checkpoint.id != assignment.owner
            || checkpoint.symbol != assignment.symbol
            || checkpoint.timers.len() > CAPACITY
            || checkpoint.processed == u64::MAX
        {
            return Err(Error::invalid("常驻检查点不属于当前插件或合约"));
        }
        for (key, timer) in &checkpoint.timers {
            check_timer_key(key)?;
            Timer::at(timer.due_us, timer.expires_us)?;
        }
        let api = TradingApi::assigned(assignment.owner.clone(), assignment.contract());
        let state = resident::Permissions::new(checkpoint, &api, plugin.binding.paused);
        let host = Callback {
            ledger: self.ledger.clone(),
            schedule: self.market_schedule,
            revoked: Notify::new(),
            dirty: self.plugins.dirty.clone(),
        };
        let task = Arc::new(Task {
            api,
            host,
            clock: self.clock.clone(),
            wake: Arc::default(),
            inbox: Mutex::new(Inbox::new(state, Some(Box::new(plugin)))),
        });
        task.start(self);
        Ok(task)
    }
}

impl Runtime {
    fn registry(&self) -> std::sync::MutexGuard<'_, Registry> {
        self.instances.lock().unwrap()
    }

    fn residents(&self) -> Vec<Arc<Task<Callback>>> {
        self.registry().residents().cloned().collect()
    }

    pub fn symbols(&self) -> Vec<String> {
        self.residents()
            .into_iter()
            .flat_map(|s| s.symbols())
            .collect()
    }

    pub(super) fn subscription_result(&self, result: &Result<()>) {
        for task in self.residents() {
            task.subscription_error(result.as_ref().err().map(|e| e.message.as_str()));
        }
    }

    pub(super) fn market_lost(&self) {
        if self.residents().iter().any(|s| s.subscribed()) {
            self.disconnect();
        }
    }

    // 同一帧固定两个接收方。空键是账户策略，单合约退出可以与它同时运行。
    pub(in crate::runtime) fn quote_sinks(
        &self,
        symbol: &str,
        pushed: bool,
    ) -> (
        Option<Arc<Leg>>,
        Option<impl FnOnce(Arc<PriceData>, Option<MarketSession>)>,
    ) {
        let (leg, task) = {
            let registry = self.registry();
            (
                registry.tasks.get(symbol).cloned(),
                registry.listener(symbol),
            )
        };
        let deliver = task
            .filter(|s| pushed && s.listens(symbol))
            .map(|task| move |q, session| task.push_quote(q, session));
        (leg, deliver)
    }

    pub fn shutdown(&self) {
        self.disarm();
    }

    /// Keep the market subscription and its revision. Only the account
    /// snapshot needs to be rebuilt, independently of UI or execution work.
    pub(in crate::runtime) fn invalidate_where(&self, affected: impl Fn(Option<&str>) -> bool) {
        for task in self.residents() {
            if affected(task.api.contract()) {
                task.invalidate();
            }
        }
    }

    pub(in crate::runtime) fn invalidate_contract(&self, symbol: &str, cutoff: i64) {
        let listener = self.registry().listener(symbol);
        if let Some(task) = listener {
            task.withdraw(symbol, cutoff);
        }
        self.refresh();
    }

    pub fn disconnect(&self) {
        let entries = self.registry();
        self.revision.fetch_add(1, Ordering::AcqRel);
        for s in entries.residents() {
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
        let recipients: Vec<_> = self.residents().into_iter().filter(|s| s.live()).collect();
        if recipients.is_empty() {
            return None;
        }
        let cursor = book.begin_events(symbol, recipients.iter().map(|s| s.api.contract()));
        Some(Report { recipients, cursor })
    }

    /// Input for validated pushes or recorded events. Snapshots never enter here.
    pub fn publish(&self, symbol: &str, event: Event) {
        if event.symbol().is_none_or(|k| k == symbol) {
            let listener = self.registry().listener(symbol);
            if let Some(task) = listener {
                task.push(event);
            }
        }
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        self.shutdown();
    }
}

// 同一次回报只投递给事务开始时已注册的实例。
pub(in crate::runtime) struct Report {
    recipients: Vec<Arc<Task<Callback>>>,
    cursor: axile_accounting::resident::EventCursor,
}

impl Report {
    pub(in crate::runtime) fn finish(self, book: &mut axile_accounting::resident::Resident) {
        let changes = book.finish_events(self.cursor);
        for task in &self.recipients {
            let ready = match task.api.contract() {
                None => {
                    book.account_reconciled() && changes.positions.values().all(Option::is_some)
                }
                Some(k) => book.positions_trusted() && changes.positions.get(k) != Some(&None),
            };
            if !ready {
                task.invalidate();
            }
        }
        let orders = changes
            .orders
            .into_iter()
            .map(|o| Event::Order(Box::new(o)));
        let fills = changes.fills.into_iter().map(|f| Event::Fill(Box::new(f)));
        let positions = changes
            .positions
            .into_iter()
            .filter_map(|(k, p)| Some(Event::Position(Some((k, p?)))));
        for event in orders.chain(fills).chain(positions) {
            if let Some(task) = event
                .symbol()
                .and_then(|k| self.recipients.iter().find(|s| s.api.accepts(k)))
            {
                task.push(event);
            }
        }
    }
}
