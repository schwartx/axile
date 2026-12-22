//! 单账户进程。只有券商、用户组合和交易算法跨越 Python 边界。
pub(crate) mod catalog;
pub(crate) mod clock;
mod config;
mod connection;
mod error;
pub(crate) mod execution;
pub(crate) mod ledger;
pub(crate) mod api;
mod broker;
mod codec;
pub(crate) mod price;
mod quotes;
mod replay;
pub(crate) use execution::Control;
pub(crate) mod history;
mod orders;
pub(crate) mod quota;
pub(crate) mod schedule;
mod server;
mod service;
mod signal;
mod watch;

pub(crate) use crate::pb;

use ledger::Ledger;
use quota::session::Risk;
use broker::Broker;
use replay::Replay;
use axile_storage::account as db;
pub(crate) use error::{Error, Result};
use pb::watch_request::Topic;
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

pub(crate) fn id() -> String {
    Uuid::new_v4().simple().to_string()
}

fn encode(value: &Value) -> Vec<u8> {
    serde_json::to_vec(value).expect("JSON value")
}

type Permit = OwnedMutexGuard<()>;
type Gate = Arc<AsyncMutex<()>>;

pub(crate) struct Account {
    pub path: String,
    pub account_id: i64,
    pub instance: String,
    pub key: String,
    pub broker_type: String,
    pub market_schedule: axile_accounting::market::MarketSchedule,
    pub clock: Arc<clock::Clock>,
    pub config: Mutex<Value>,
    pub broker: Broker,
    pub ledger: Ledger,
    quotes: Mutex<quotes::Quotes>,
    pub risk: Risk,
    pub replay: Arc<Replay>,
    resources: Mutex<()>,
    pub quota: quota::QuotaStream,
    instrument_epoch: Mutex<String>,
    signals: Option<signal::Queries>,
    pub(crate) settings: Value,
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

pub(crate) struct Running {
    pub account: Arc<Account>,
    pub port: u16,
    pub worker: tokio::task::JoinHandle<Result<()>>,
}

pub(crate) struct Startup {
    pub database: String,
    pub account_id: i64,
    pub token: String,
    pub socket: Option<String>,
    pub diagnostic: bool,
    pub settings: Value,
    pub clock: Arc<clock::Clock>,
}

impl Account {
    pub(crate) fn descriptor(&self) -> &Value {
        &self.settings["brokers"][&self.broker_type]
    }

    pub fn start(startup: Startup, ledger: Ledger, broker: Broker) -> Result<Option<Running>> {
        let Startup {
            database,
            account_id,
            token,
            socket,
            diagnostic,
            settings,
            clock,
        } = startup;
        let path = Path::new(&database);
        let lock = axile_storage::lock_account(path,account_id).map_err(|_| Error::busy("账户进程已存在"))?;
        let config = db::account_get(&database, &json!({"account_id":account_id}))?;
        if config.is_null() || !config["archived_at"].is_null() {
            return Ok(None);
        }
        let broker_type = config["broker_type"].as_str().unwrap().to_owned();
        let market_id = config["market"].as_str().unwrap();
        let market_schedule = settings["markets"][market_id].as_str()
            .ok_or_else(|| Error::invalid(format!("未注册市场 {market_id}")))?
            .parse().map_err(Error::invalid)?;
        let key = db::config_key(&broker_type, &config["account_config"])?;
        let instance = id();
        let binding = json!({"account_id":account_id,"instance_id":instance,"config_key":key});
        if db::connection_begin(&database, &binding)?.is_null() {
            return Err(Error::internal("无法注册账户实例"));
        }
        db::control_monitor_recover(
            &database,
            &json!({"account_id":account_id,"now_ms":clock.ms()}),
        )?;
        clock.install();
        let replay = Replay::new();
        let account = Arc::new(Self {
            path: database,
            account_id,
            quota: quota::QuotaStream::new(instance.clone()),
            instance,
            key,
            signals: (settings["brokers"][&broker_type]["signal"] == true).then(signal::Queries::new),
            broker_type,
            market_schedule,
            config: Mutex::new(config),
            broker,
            clock,
            settings,
            ledger,
            quotes: Default::default(),
            risk: Risk::default(),
            replay,
            resources: Mutex::new(()),
            instrument_epoch: Mutex::default(),
            slot: Gate::default(),
            admission: Gate::default(),
            terminating: Gate::default(),
            orders: Gate::default(),
            schedule: Mutex::default(),
            connection: Mutex::default(),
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
        account.replay.bind(&account);
        account.broker.bind(&account)?;
        account.recover()?;
        if !diagnostic {
            account.configure()?;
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
        self.shutdown.notify_one();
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
            .ok_or_else(|| Error::busy("账户正在执行或查询"))
    }

    pub fn wake(&self) {
        self.maintenance.notify_one();
        self.timer.notify_one();
    }

    pub fn notify(&self, topic: Topic) {
        self.watch.notify(topic);
    }

    async fn blocking<T: Send + 'static>(
        self: &Arc<Self>,
        work: impl FnOnce(&Arc<Self>) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let account = self.clone();
        tokio::task::spawn_blocking(move || work(&account)).await?
    }

    async fn run(
        self: Arc<Self>,
        server: server::Server,
        writer: ledger::TradeWriter,
        _lock: File,
    ) -> Result<()> {
        let mut maintenance = tokio::spawn(self.clone().maintain());
        let mut timer = tokio::spawn(self.clone().schedule());
        tokio::select! {
            _ = self.shutdown.notified()=>(),
            _ = &mut maintenance=>(),
            _ = &mut timer=>(),
        }
        self.stop(false);
        maintenance.abort();
        timer.abort();
        if self.lost.load(Ordering::Acquire) {
            let _ = self.terminate_active().await;
        }
        let _slot = self.slot.lock().await;
        let _orders = self.orders.lock().await;
        let _termination = self.terminating.lock().await;
        let result = self
            .blocking(move |account| {
                let close = account.close();
                let storage = account.ledger.close_writer(writer);
                db::unlisten_database();
                close.and(storage)
            })
            .await;
        self.watch.close();
        self.quota.close();
        self.clock.uninstall();
        server.stop().await?;
        result
    }
}
