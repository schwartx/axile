//! 单账户进程。所有交易接口使用相同的 ABI、额度与账本。
pub mod broker;
pub mod catalog;
pub mod clock;
mod config;
pub use config::prepare_creation;
pub mod conditional;
mod connection;
pub use connection::connection_checks;
mod error;
pub mod execution;
pub mod ledger;
pub mod plugins;
pub mod price;
pub mod protection;
pub mod quotes;
pub mod replay;
pub(crate) use execution::Control;
pub mod history;
mod orders;
pub mod quota;
pub mod schedule;
mod server;
pub mod service;
mod signal;
pub use signal::signal_market;
pub mod timing;
pub mod trace;
mod watch;

pub(crate) use crate::pb;
pub const PROTOCOL_VERSION: u32 = 43;

use axile_storage::account as db;
use broker::Broker;
pub use error::{Error, Result};
use ledger::Ledger;
use pb::watch_request::Topic;
use quota::session::Risk;
use replay::Replay;
use serde_json::{json, Value};
use std::{
    fs::File,
    path::Path,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex,
    },
};
use tokio::sync::{Mutex as AsyncMutex, Notify, OwnedMutexGuard};
use uuid::Uuid;

pub fn id() -> String {
    Uuid::new_v4().simple().to_string()
}

type Permit = OwnedMutexGuard<()>;
type Gate = Arc<AsyncMutex<()>>;

#[derive(Clone, Copy)]
pub(super) enum AccountEvent {
    Maintenance,
    Schedule,
    Conditional,
    PluginRefresh,
    Stop,
}

pub struct Account {
    pub path: String,
    pub account_id: i64,
    pub instance: String,
    pub key: String,
    pub plugin: crate::broker_registry::Plugin,
    pub market_schedule: axile_accounting::market::MarketSchedule,
    pub clock: Arc<clock::Clock>,
    pub runtime: tokio::runtime::Handle,
    pub config: Mutex<Value>,
    broker: Mutex<Option<Arc<Broker>>>,
    simulation_market: Mutex<Option<(Arc<Broker>, quota::session::Session)>>,
    mark_pending: AtomicBool,
    pub owner: std::sync::Weak<Account>,
    pub ledger: Ledger,
    subscriptions: Mutex<broker::Subscriptions>,
    plugins: Arc<plugins::Runtime>,
    pub protection: protection::Protections,
    pub risk: Risk,
    replay: Mutex<Replay>,
    resources: Mutex<()>,
    pub(crate) quota: quota::QuotaStream,
    public_fields: Value,
    notify_timeout: bool,
    strategy: Strategy,
    // 从受理到最终提交独占 slot。终止只等 admission，不等交易结束。
    slot: Gate,
    admission: Gate,
    terminating: Gate,
    orders: Gate,
    execution: Mutex<Option<execution::Execution>>,
    schedule: Mutex<schedule::Schedule>,
    connection: Mutex<connection::Connection>,
    pub generation: AtomicU64,
    cancellations: Mutex<orders::Cancellations>,
    updates: config::Updates,
    repair: Mutex<history::Repair>,
    watch: watch::Topics,
    maintenance: Notify,
    timer: Notify,
    shutdown: Notify,
    closing: AtomicBool,
    lost: AtomicBool,
}

pub struct Running {
    pub account: Arc<Account>,
    pub port: u16,
    pub worker: tokio::task::JoinHandle<Result<()>>,
}

pub struct Startup {
    pub database: String,
    pub account_id: i64,
    pub token: String,
    pub socket: Option<String>,
    pub diagnostic: bool,
    pub notification_hash: String,
    pub notify_timeout: bool,
    pub strategy: Strategy,
    pub clock: Arc<clock::Clock>,
}

impl Account {
    pub fn start(startup: Startup) -> Result<Option<Running>> {
        let Startup {
            database,
            account_id,
            token,
            socket,
            diagnostic,
            notification_hash,
            notify_timeout,
            clock,
            strategy,
        } = startup;
        if token.is_empty() {
            return Err(Error::invalid("账户访问令牌不能为空"));
        }
        let path = Path::new(&database);
        let lock = axile_storage::lock_account(path, account_id)
            .map_err(|_| Error::busy("账户进程已存在"))?;
        let config = db::account_get(&database, &json!({"account_id":account_id}))?;
        if config.is_null() || !config["archived_at"].is_null() {
            return Ok(None);
        }
        trace::prepare();
        let broker_type = config["broker_type"].as_str().unwrap();
        let plugin = crate::broker_registry::resolve(broker_type)?;
        let descriptor = plugin.descriptor();
        let fields = crate::broker_registry::form_fields(descriptor, false);
        let public_fields = json!({
            "default_notification_hash": notification_hash,
            "broker_fields": {broker_type: fields},
        });
        let market_id = config["market"].as_str().unwrap();
        let market = &descriptor["market"];
        let market_schedule = match market["id"].as_str() {
            Some(id) if id == market_id => market["schedule"].as_str(),
            None => plugin.manifest["markets"][market_id]
                .as_str()
                .or(crate::broker_registry::market_schedule(market_id)?),
            _ => None,
        }
        .ok_or_else(|| Error::invalid(format!("未注册市场 {market_id}")))?
        .parse()
        .map_err(Error::invalid)?;
        let instance = id();
        let binding = db::connection_begin(
            &database,
            &json!({
                "account_id":account_id, "instance_id":instance,
                "broker_type":broker_type, "account_config":config["account_config"],
            }),
        )?;
        let key = binding["config_key"]
            .as_str()
            .ok_or_else(|| Error::internal("无法注册账户实例"))?
            .to_owned();
        db::control_monitor_recover(
            &database,
            &json!({"account_id":account_id,"now_ms":clock.ms()}),
        )?;
        let ledger = Ledger::new(Some(clock.now()));
        if plugin.manifest["signal"] == true {
            // 模拟委托不跨账户进程保留。
            ledger
                .lock()
                .reconcile_orders(Vec::new(), 0, false, None, clock.now())?;
        }
        let plugins = Arc::new(plugins::Runtime::default());
        ledger.attach_plugins(Arc::downgrade(&plugins));
        let protection = protection::Protections::load(&database, account_id)?;
        clock.install();
        let account = Arc::new_cyclic(|owner| Self {
            owner: owner.clone(),
            path: database,
            account_id,
            quota: quota::QuotaStream::new(instance.clone()),
            instance,
            key,
            plugin,
            market_schedule,
            config: Mutex::new(config),
            broker: Default::default(),
            simulation_market: Default::default(),
            mark_pending: AtomicBool::new(false),
            runtime: tokio::runtime::Handle::current(),
            clock,
            public_fields,
            notify_timeout,
            strategy,
            ledger,
            subscriptions: Mutex::default(),
            plugins,
            protection,
            risk: Risk::default(),
            replay: Mutex::default(),
            resources: Mutex::new(()),
            slot: Gate::default(),
            admission: Gate::default(),
            terminating: Gate::default(),
            orders: Gate::default(),
            schedule: Mutex::default(),
            connection: Mutex::new(connection::Connection::new(
                binding["previous_failure"].clone(),
            )),
            generation: AtomicU64::new(0),
            execution: Mutex::default(),
            cancellations: Mutex::default(),
            updates: config::Updates::default(),
            repair: Mutex::default(),
            watch: watch::Topics::default(),
            maintenance: Notify::new(),
            timer: Notify::new(),
            shutdown: Notify::new(),
            closing: AtomicBool::new(false),
            lost: AtomicBool::new(false),
        });
        account.configure_replay();

        account.recover()?;
        if !diagnostic {
            account.configure()?;
            account.configure_instances()?;
            account.plugins.orders.store(
                !axile_storage::resident::live_orders(&account.path, account_id)?.is_empty(),
                Ordering::Release,
            );
        }
        let weak = Arc::downgrade(&account);
        db::listen_database(&account.path, move |changes| {
            if let Some(account) = weak.upgrade() {
                for (owner, source) in changes {
                    account.watch.changed(owner == account.account_id, source);
                }
            }
        })?;
        let writer = account.ledger.start_writer(&account.path, account_id)?;
        let server = server::start(account.clone(), token, socket)?;
        let port = server.port;
        let worker = tokio::spawn(account.clone().run(server, writer, lock));
        Ok(Some(Running {
            account,
            port,
            worker,
        }))
    }

    pub fn active(&self) -> bool {
        !self.closing.load(Ordering::Acquire)
    }

    pub fn stop(&self, lost: bool) {
        if lost {
            self.lost.store(true, Ordering::Release);
        }
        self.closing.store(true, Ordering::Release);
        self.plugins.shutdown();
        self.emit(AccountEvent::Stop);
    }

    fn require_active(&self) -> Result<()> {
        if self.active() {
            Ok(())
        } else {
            Err(Error::unavailable("账户进程停止受理新操作"))
        }
    }

    fn current(&self) -> Result<()> {
        self.require_active()?;
        loop {
            let portfolio = self.config.lock().unwrap()["portfolio_id"].clone();
            let valid = db::account_runtime_valid(
                &self.path,
                &json!({"account_id":self.account_id,
                "instance_id":self.instance,"config_key":self.key,"portfolio_id":portfolio}),
            )?;
            if self.config.lock().unwrap()["portfolio_id"] != portfolio {
                continue;
            }
            if valid != true {
                self.stop(false);
                return Err(Error::unavailable("账户已停用或实例已失效"));
            }
            return self.require_active();
        }
    }

    fn idle(&self) -> bool {
        self.active() && !self.updates.pending() && self.terminating.try_lock().is_ok()
    }

    fn reserve(&self) -> Result<Permit> {
        self.slot
            .clone()
            .try_lock_owned()
            .ok()
            .filter(|_| self.idle())
            .ok_or_else(|| {
                // @trace 账户忙，本次操作未开始
                trace!();
                Error::busy("账户正在执行或查询")
            })
    }

    pub(super) fn emit(&self, event: AccountEvent) {
        match event {
            AccountEvent::Maintenance => self.maintenance.notify_one(),
            AccountEvent::Schedule => self.timer.notify_one(),
            AccountEvent::Conditional => self.protection.wake.notify_one(),
            AccountEvent::PluginRefresh => self.plugins.refresh(),
            AccountEvent::Stop => self.shutdown.notify_one(),
        }
    }

    pub(super) fn wake_conditional(&self) {
        self.emit(AccountEvent::Conditional);
    }

    pub fn wake(&self) {
        self.emit(AccountEvent::Maintenance);
        self.emit(AccountEvent::Schedule);
    }

    pub fn notify(&self, topic: Topic) {
        self.watch.notify(topic);
    }

    async fn blocking<T: Send + 'static>(
        self: &Arc<Self>,
        work: impl FnOnce(&Arc<Self>) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let account = self.clone();
        tokio::task::spawn_blocking(trace::Operation::capture(move || work(&account))).await?
    }

    async fn run(
        self: Arc<Self>,
        server: server::Server,
        writer: ledger::TradeWriter,
        _lock: File,
    ) -> Result<()> {
        let mut subscriptions = tokio::spawn(self.clone().maintain_plugins());
        if self.protection.has_active() {
            self.emit(AccountEvent::Maintenance);
        }
        let mut maintenance = tokio::spawn(self.clone().maintain());
        let mut timer = tokio::spawn(self.clone().schedule());
        tokio::select! {
            _ = self.shutdown.notified()=>(),
            _ = &mut maintenance=>(),
            _ = &mut subscriptions=>(),
            _ = &mut timer=>(),
        }
        self.stop(false);
        self.risk.interrupt();
        self.plugins.refresh();
        self.wake_conditional();
        if !subscriptions.is_finished() {
            let _ = subscriptions.await;
        }
        maintenance.abort();
        timer.abort();
        if self.lost.load(Ordering::Acquire) {
            let _ = self.terminate_active().await;
        }
        self.plugins.active.closed().await;
        let _slot = self.slot.lock().await;
        let _orders = self.orders.lock().await;
        let _termination = self.terminating.lock().await;
        let result = self
            .blocking(move |account| {
                let close = account.close();
                broker::public::close();
                let storage = account.ledger.close_writer(writer);
                db::unlisten_database();
                close.and(storage)
            })
            .await;
        self.watch.close();
        self.quota.close();
        self.clock.uninstall();
        self.updates.drain().await;
        server.stop().await?;
        result
    }
}

impl Account {
    fn balances_changed(&self) {
        self.emit(AccountEvent::Conditional);
        self.notify(Topic::Assets);
        self.notify(Topic::Estimate);
    }

    fn activity_changed(&self) {
        self.emit(AccountEvent::Conditional);
        self.notify(Topic::Orders);
        self.notify(Topic::Activity);
    }
}

mod standalone;
pub use execution::driver::Strategy;
pub use standalone::{start_account, validate_connection};
