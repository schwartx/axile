//! 账户的阻塞工作线程推进引擎。插件只接收命令和完成通知，不参与定时和额度调度。
use super::{executor::Executor, planning::Inputs, reduction, Control};
use crate::runtime::{
    quota::{counters::Counters, session::Session},
    Account, Error, Result,
};
use axile_accounting::engine::{
    Action, Command, Failure, Notice, OrderRequest, Reply, Start, TradingPermission,
};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::task::JoinSet;

#[derive(Default)]
pub(super) struct AlgorithmState {
    pub name: String,
    pub initial: Option<super::price::PriceData>,
    pub reference: Option<(f64, i64)>,
    pub conversion: Option<Box<axile_accounting::assets::Conversion>>,
    pub rejection: Option<axile_accounting::sizing::Sizing>,
    pub option: Option<(String, String)>,
    pub tick: Option<f64>,
    pub instrument: Option<(crate::pb::Instrument, Option<u64>)>,
}

pub enum Response {
    Success(Reply),
    Failed(Error, Failure),
    Fatal(Error),
}
/// The host chooses the portfolio and handles algorithm events. Only the
/// account engine submits orders, enforces limits and applies reports.
pub struct Strategy {
    pub portfolio: Box<Portfolio>,
    pub algorithms: Box<dyn Fn() -> Arc<dyn Algorithms> + Send + Sync>,
    pub forms: Option<Forms>,
}

pub type Portfolio = dyn Fn(&Account, &str, Option<&str>, &Value) -> Result<Value> + Send + Sync;

pub type QuoteCallback = Box<dyn Fn(Option<super::price::PriceData>) + Send + Sync>;
pub type Unsubscribe = Box<dyn FnOnce() + Send>;
pub struct Forms {
    pub subscribe_quotes:
        Box<dyn Fn(&Value, &[String], QuoteCallback) -> Result<Unsubscribe> + Send + Sync>,
    pub custom_quotes: Box<dyn Fn(&str, Vec<String>, &Value) -> Result<Value> + Send + Sync>,
    pub algorithms: Box<dyn Fn(&Value) -> Result<()> + Send + Sync>,
    pub notification: Box<dyn Fn(&str) -> Result<()> + Send + Sync>,
    pub default_notification: String,
}

/// One algorithm session per execution. It never owns the broker or ledger.
pub trait Algorithms: Send + Sync {
    fn prepare(&self, _symbol: &str, _config: &Value, _broker: &str, _model: &str) -> Result<bool> {
        Ok(false)
    }
    fn launch(self: Arc<Self>, leg: Leg) -> Result<()>;
    fn deliver(&self, notices: Vec<Notice>) -> Result<()>;
    fn close(&self) -> Result<()> {
        Ok(())
    }
    fn memory(&self, _symbol: &str) -> Result<Value> {
        Ok(serde_json::json!({}))
    }
}

pub struct Leg {
    pub api: axile_accounting::engine::TradingApi,
    pub run: Arc<Run>,
    pub command: Arc<Command>,
    pub feed: super::feed::SharedFeed,
}

impl Leg {
    /// Deadlines use the account's monotonic clock, including during offline runs.
    pub fn now(&self) -> f64 {
        self.run.control.clock.monotonic()
    }

    pub fn direct(&self) -> bool {
        matches!(
            self.api.permission(&self.run.engine.driver()),
            Ok(TradingPermission::Direct(_))
        )
    }

    pub fn holdings(
        &self,
    ) -> axile_accounting::resident::LedgerResult<axile_accounting::resident::PositionQuantities>
    {
        let engine = &self.run.engine;
        self.api.position(&engine.driver(), &engine.ledger.lock())
    }

    // Keep the feed locked until the driver ticket and its decision are visible together.
    pub(super) fn request(
        &self,
        intent: Intent,
        deadline: Option<f64>,
        decision: Option<super::price::PriceData>,
    ) -> Result<u64> {
        let engine = &self.run.engine;
        let mut feed = self.feed.lock().unwrap();
        let ticket = self.api.request(
            &mut engine.driver(),
            &mut engine.ledger.lock(),
            intent,
            deadline,
        )?;
        if let Some(decision) = decision {
            feed.remember(ticket, decision);
        }
        Ok(ticket)
    }

    fn decision_quote(&self) -> Result<super::price::PriceData> {
        self.run
            .engine
            .quotes
            .get(self.symbol())
            .ok_or_else(|| Error::unavailable("执行缺少行情快照"))
    }

    /// 自主实例显式给出买卖和开平，仍由 Feed 绑定行情证据、唤醒原执行器。
    pub fn submit_order(&self, order: OrderRequest, deadline: Option<f64>) -> Result<u64> {
        let ticket = self.request(
            Intent::Direct(order),
            deadline,
            Some(self.decision_quote()?.into()),
        )?;
        self.run.control.wake.notify_one();
        Ok(ticket)
    }

    /// 调仓和独立减仓算法读取本腿进度。
    pub fn position(
        &self,
    ) -> axile_accounting::resident::LedgerResult<axile_accounting::engine::PositionView> {
        let engine = &self.run.engine;
        engine
            .driver()
            .strategy_position(&engine.ledger.lock(), &self.run.key, self.command.leg)
    }
}

use axile_accounting::engine::{Intent, QuoteRequest};

impl Run {
    pub fn require_market_trades(&self, symbol: &str) -> Result<()> {
        let args = serde_json::json!(symbol);
        match &self.market_stream {
            Some(stream) => stream.request("require_market_trades", &args, None, None),
            None => self.broker.query("require_market_trades", args),
        }
        .map(drop)
    }

    pub fn refresh_signal_quote(&self, symbol: &str) -> Result<()> {
        if self.market_stream.is_some() {
            return Ok(());
        }
        self.control
            .checkpoint(self.engine.ledger.lock().interruption())?;
        let quotes = self
            .broker
            .quotes(&[symbol], crate::runtime::broker::QuoteUse::Snapshot)?;
        self.control
            .checkpoint(self.engine.ledger.lock().interruption())?;
        if !quotes.contains_key(symbol) {
            return Err(Error::unavailable(format!("{symbol} 缺少模拟行情")));
        }
        Ok(())
    }

    pub fn id(&self) -> &str {
        &self.key
    }
}

impl Leg {
    pub fn tick_size(&self) -> Option<f64> {
        self.run.strategies.lock().unwrap()[self.symbol()].tick
    }
    pub fn execution_id(&self) -> &str {
        self.run.id()
    }

    pub fn symbol(&self) -> &str {
        &self.command.symbol
    }

    /// Freeze the quote used for the host decision with its order intent.
    pub fn submit(
        &self,
        decide: impl FnOnce(&Value, &Value) -> Result<QuoteRequest>,
    ) -> Result<u64> {
        let quote = self.decision_quote()?;
        let order = decide(
            super::planning::algorithm(&self.run, self.symbol())?,
            &quote.payload(),
        )?;
        let ticket = self.request(Intent::Submit(order), None, Some(quote))?;
        self.run.control.wake.notify_one();
        Ok(ticket)
    }

    pub fn cancel(&self, handle: u64, deadline: f64) -> Result<u64> {
        let ticket = self.request(Intent::Cancel(handle), Some(deadline), None)?;
        self.run.control.wake.notify_one();
        Ok(ticket)
    }

    pub fn finish(self, failure: Option<Failure>) {
        self.run.complete(
            self.command,
            Response::Success(Reply {
                failure,
                ..Default::default()
            }),
        );
    }
}

pub struct Run {
    pub(super) market_stream: Option<Arc<crate::runtime::broker::Broker>>,
    pub broker: Arc<crate::runtime::broker::Broker>,
    pub key: String,
    pub engine: Arc<Executor>,
    pub inputs: Inputs,
    pub control: Arc<Control>,
    pub(super) session: Session,
    pub(super) exit: Option<super::reduction::Exit>,
    completed: Mutex<Vec<(Arc<Command>, Response)>>,
    pub(super) strategies: Mutex<HashMap<String, AlgorithmState>>,
    pub(super) algorithms: Arc<dyn Algorithms>,
}
impl Run {
    fn trace_owner(&self, id: u64) {
        crate::runtime::trace::owner(id, self.inputs.account_id, &self.key);
    }
    pub fn complete(&self, cmd: Arc<Command>, reply: Response) {
        self.completed.lock().unwrap().push((cmd, reply));
        self.control.wake.notify_one();
    }
    pub(super) fn checkpoint(&self) -> Result<()> {
        self.engine
            .ledger
            .read(|book| self.control.checkpoint(book.interruption()))
    }
    async fn respond(&self, cmd: &Command, response: Response) -> Result<()> {
        let _trace = crate::runtime::trace::observe(self.engine.trace_leg(cmd.leg));
        let launch = matches!(cmd.action, Action::Launch);
        if launch {
            self.broker
                .host
                .streams
                .remove_owner(&cmd.symbol, self.engine.owner);
        }
        let mut driver = self.engine.driver();
        let mut book = self.engine.ledger.lock();
        let mut risk = self.engine.risk.lock().unwrap();
        let reply = match response {
            Response::Success(reply) => reply,
            Response::Fatal(e) => return Err(e),
            Response::Failed(error, failure) => {
                if let Some(stop) = error.details.get("termination") {
                    if matches!(cmd.action, Action::Stop(..) | Action::Cleanup(_))
                        || book.execution() != Some(&self.key)
                    {
                        return Err(error);
                    }
                    driver.stop_engine(&self.key, stop["mode"] == "cancel_pending")?;
                    if launch {
                        return Ok(());
                    }
                } else if matches!(
                    cmd.action,
                    Action::Plan(_)
                        | Action::CheckOrders
                        | Action::QueryOrders
                        | Action::Subscribe(_)
                        | Action::Stop(..)
                ) {
                    return Err(error);
                }
                Reply {
                    failure: Some(failure),
                    ..Default::default()
                }
            }
        };
        if launch {
            driver.strategy_finished(&self.key, cmd.leg, reply.failure)?;
        } else {
            if book.execution() != Some(&self.key) {
                self.control.checkpoint(book.interruption())?;
            }
            driver.respond(
                &mut book,
                &mut risk.flow,
                &self.key,
                cmd,
                reply,
                self.control.clock.monotonic(),
            )?;
            if let Action::Plan(candidates) = &cmd.action {
                drop(risk);
                drop(book);
                drop(driver);
                let account = self.broker.account()?;
                account.route_bases(self, candidates).await?;
                let driver = self.engine.driver();
                for (symbol, _) in super::planning::tradable(candidates) {
                    if let Some((initial, target)) = driver.planned_position(symbol) {
                        account.residents.publish(
                            symbol,
                            crate::runtime::resident::Event::Target {
                                execution: self.key.clone(),
                                initial,
                                target,
                            },
                        );
                    }
                }
                if let Some(replay) = self.engine.ledger.replay() {
                    let strategies = self.strategies.lock().unwrap();
                    for (symbol, _) in super::planning::tradable(candidates) {
                        if let (Some((start, target)), Some(strategy)) =
                            (driver.planned_position(symbol), strategies.get(symbol))
                        {
                            replay.observe("/execution", |_| Some(serde_json::json!({
                                "phase":"target", "execution_id":self.key, "symbol":symbol,
                                "algorithm":strategy.name, "start_position":start, "target_quantity":target
                            })));
                        }
                    }
                }
            }
        }
        Ok(())
    }
    fn advance(&self) -> Result<(axile_accounting::engine::Batch, bool)> {
        let _trace = crate::runtime::trace::observe(self.engine.owner);
        let mut driver = self.engine.driver();
        let mut book = self.engine.ledger.lock();
        if self.exit.is_none() && book.execution() != Some(&self.key) {
            self.control.checkpoint(book.interruption())?;
            return Err(Error::unavailable("执行账本已切换"));
        }
        let mut risk = self.engine.risk.lock().unwrap();
        if let Some(cancel) = self.control.stop_requested(book.interruption()) {
            driver.stop_engine(&self.key, cancel)?;
            risk.wake();
        }
        let clock = &self.control.clock;
        let ms = clock.ms();
        let waiting = risk.flow.quota.waiting_entries().len();
        let activity_version = book.session.activity.version;
        let batch = driver.advance(&mut book, &mut risk.flow, &self.key, clock.monotonic(), ms)?;
        // 执行器预检入队时尚未扣额，也需要唤醒监控。
        if waiting != risk.flow.quota.waiting_entries().len() {
            if let Some(account) = &self.session.account {
                account.stream.queue_changed();
            }
        }
        if let Some(event) = risk
            .flow
            .quota
            .next(ms)
            .and_then(|id| risk.waiters.get(&id))
        {
            event.notify_one();
        }
        Ok((batch, book.session.activity.version != activity_version))
    }
    fn discard(&self, ticket: u64) {
        let mut driver = self.engine.driver();
        let mut risk = self.engine.risk.lock().unwrap();
        let next = driver.discard_operation(&mut risk.flow, ticket, self.control.clock.ms());
        risk.signal(next);
    }
    async fn process(
        run: &Arc<Self>,
        account: &Account,
        workers: &mut JoinSet<(Arc<Command>, Response)>,
    ) -> Result<()> {
        loop {
            let replies = std::mem::take(&mut *run.completed.lock().unwrap());
            for (cmd, reply) in replies {
                run.respond(&cmd, reply).await?;
            }
            while let Some(done) = workers.try_join_next() {
                let (cmd, reply) = done?;
                run.discard(cmd.ticket);
                run.respond(&cmd, reply).await?;
            }
            if let Some(exit) = &run.exit {
                exit.check(account)?;
            }
            let (batch, activity_changed) = run.advance()?;
            if activity_changed {
                account.activity_changed();
            }
            // A plugin can wake the account without producing a ledger notice.
            run.algorithms.deliver(batch.completed)?;
            for cmd in batch.commands {
                let cmd = Arc::new(cmd);
                if matches!(cmd.action, Action::Launch) {
                    run.trace_owner(cmd.leg);
                    let api = run.engine.driver().trading_api(&run.key, cmd.leg)?;
                    let feed = run.broker.host.streams.register(run, api.clone());
                    run.algorithms.clone().launch(Leg {
                        api,
                        run: run.clone(),
                        command: cmd,
                        feed,
                    })?;
                } else {
                    if matches!(cmd.action, Action::Subscribe(_)) {
                        account.progress(&run.key, "executing");
                    }
                    let run = run.clone();
                    let scope = run.session.scope();
                    workers.spawn_blocking(crate::runtime::trace::Operation::capture(move || {
                        let reply = super::dispatch::with_command(
                            &run.session.identity.instance_id,
                            &run.engine,
                            &cmd,
                            || {
                                run.session
                                    .with_scope(scope, || super::commands::perform(&run, &cmd))
                            },
                        );
                        (cmd, reply)
                    }));
                }
            }
            if batch.finished {
                return Ok(());
            }
            tokio::select! {
                done=workers.join_next(),if !workers.is_empty()=>{
                    let (cmd,reply)=done.unwrap()?;
                    run.discard(cmd.ticket);
                    run.respond(&cmd,reply).await?;
                }
                _=Counters::wait(&run.control.wake,&run.control.clock,batch.wake)=>()
            }
        }
    }
}

impl Run {
    pub(super) fn start(
        account: &Account,
        key: &str,
        control: Arc<Control>,
        start: impl Into<axile_accounting::engine::ExecutionMode>,
        inputs: Inputs,
        exit: Option<super::reduction::Exit>,
    ) -> Result<Arc<Self>> {
        let session = account
            .risk
            .primary()
            .ok_or_else(|| Error::internal("缺少账户额度"))?;
        let broker = account.broker()?;
        let market_stream = account.simulation_stream();
        let algorithms = (account.strategy.algorithms)();
        let mut strategies = HashMap::new();
        if let Some(r) = &exit {
            let name = reduction::prepare(
                account,
                &*algorithms,
                &r.symbol,
                &inputs.algorithm,
                &r.model,
            )?;
            strategies.insert(
                r.symbol.clone(),
                AlgorithmState {
                    name,
                    instrument: r.instrument.clone(),
                    tick: Some(r.tick),
                    ..Default::default()
                },
            );
        }
        let engine = Executor::start(
            account,
            broker.host.quotes.clone(),
            &session,
            key,
            control.deadline(),
            start,
        )?;
        Ok(Arc::new(Run {
            market_stream,
            broker,
            key: key.into(),
            engine: Arc::new(engine),
            inputs,
            session,
            control,
            completed: Default::default(),
            strategies: Mutex::new(strategies),
            algorithms,
            exit,
        }))
    }
    pub(super) fn execute(run: &Arc<Self>, account: &Account) -> Result<()> {
        let engine = &run.engine;
        let key = run.id();
        run.trace_owner(engine.owner);
        engine
            .risk
            .lock()
            .unwrap()
            .executors
            .insert(engine.owner, run.control.wake.clone());
        let outcome = account.runtime.block_on(async {
            let mut workers = JoinSet::new();
            let result = Run::process(run, account, &mut workers).await;
            if result.is_err() {
                let _ = engine.driver().stop_engine(key, false);
                engine.risk.lock().unwrap().wake();
            }
            // 等待所有已发往柜台的请求退出，才能清理预留额度和订阅。
            while let Some(done) = workers.join_next().await {
                if let Ok((cmd, _)) = done {
                    run.discard(cmd.ticket);
                }
            }
            result
        });
        let closed = run.algorithms.close();
        if run.market_stream.is_some() {
            account
                .mark_pending
                .store(true, std::sync::atomic::Ordering::Release);
            account.maintenance.notify_one();
        }
        if let Some(exit) = &run.exit {
            run.broker
                .host
                .streams
                .remove_owner(&exit.symbol, engine.owner);
        } else if engine.driver().has_subscription() {
            run.broker.host.streams.clear();
            let result = account.set_execution_symbols(&[]);
            if result.is_err() {
                // @trace 结束执行行情订阅失败
                trace!();
            }
        }
        let mut driver = engine.driver();
        {
            let mut risk = engine.risk.lock().unwrap();
            risk.executors.remove(&engine.owner);
            driver.release_queued(&mut risk.flow);
            risk.signal_next(run.control.clock.ms());
        }
        if run.exit.is_some() {
            let finish = driver.finish_reduction(&mut engine.ledger.lock());
            outcome.and(closed).and(finish.map_err(Error::from))
        } else {
            outcome.and(closed)
        }
    }
}
pub(super) fn drive(
    account: &Account,
    key: &str,
    control: Arc<Control>,
    start: Start,
    inputs: Inputs,
) -> Result<Value> {
    let run = Run::start(account, key, control, start, inputs, None)?;
    Run::execute(&run, account)?;
    let engine = &run.engine;
    let (summary, assets) = {
        let driver = engine.driver();
        // 结算后的回报仍可能到达，委托结论与持仓必须取自同一份账本。
        let book = engine.ledger.lock();
        let summary = driver.engine_results(&book, key)?;
        let assets = if summary.unavailable {
            None
        } else {
            Some(super::ledger::snapshot::own_assets(
                book.read_assets(None, Some(key))?,
            ))
        };
        (summary, assets)
    };
    for (row, _, _) in &summary.rows {
        account.residents.publish(
            &row.0,
            crate::runtime::resident::Event::Outcome {
                execution: key.into(),
                status: row.1.into(),
            },
        );
    }
    let bases = account.stage_bases(&run, &summary, key)?;
    let mut result = super::output::result(&run, summary, assets)?;
    if !bases.is_empty() {
        result["resident_bases"] = serde_json::Value::Array(bases);
    }
    Ok(result)
}
