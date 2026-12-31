//! 账户的阻塞工作线程推进引擎。插件只接收命令和完成通知，不参与定时和额度调度。
use super::{executor::Executor, planning::Inputs, Control};
use crate::runtime::{
    quota::{counters::Counters, session::Session},
    Account, Error, Result,
};
use axile_accounting::engine::{
    Action, Command, ExecutionMode, Failure, Notice, OrderRequest, Reply, TradingPermission,
};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::task::JoinSet;

#[derive(Default)]
pub(super) struct AlgorithmState {
    pub name: String,
    pub previous_algorithm: Option<String>,
    pub reduction_id: Option<String>,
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

pub struct Forms {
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
    /// 旧宿主仍可通过等待取消通知退出。异步宿主应主动唤醒执行中的任务。
    fn interrupt(&self, _leg: u64) -> Result<()> {
        Ok(())
    }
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

    /// 自主实例显式给出买卖和开平，仍由 Feed 绑定行情证据、唤醒原执行器。
    pub fn submit_order(&self, order: OrderRequest, deadline: Option<f64>) -> Result<u64> {
        self.submit_direct(order, deadline, None)
    }

    /// The adapter keeps the Leg private. Resident callbacks can only use
    /// their own account's live grant, checked again after waiting for quota.
    pub fn submit_resident(
        &self,
        permit: &crate::runtime::resident::Permit,
        order: OrderRequest,
        deadline: Option<f64>,
    ) -> Result<u64> {
        use axile_accounting::engine::OrderSide;
        if !self.run.broker.account()?.residents.owns(permit) {
            return Err(Error::invalid("常驻授权不属于当前账户"));
        }
        let opening = matches!(order.side, OrderSide::BuyOpen | OrderSide::SellOpen);
        permit.check(self.symbol(), opening)?;
        self.submit_direct(order, deadline, Some((permit.clone(), opening)))
    }

    fn submit_direct(
        &self,
        order: OrderRequest,
        deadline: Option<f64>,
        guard: Option<(crate::runtime::resident::Permit, bool)>,
    ) -> Result<u64> {
        let quote = self
            .run
            .engine
            .quotes
            .get(self.symbol())
            .ok_or_else(|| Error::unavailable("执行缺少行情快照"))?;
        let mut feed = self.feed.lock().unwrap();
        let ticket = feed.request(Intent::Direct(order), deadline, Some(quote))?;
        if let Some(guard) = guard {
            feed.guards.insert(ticket, guard);
        }
        drop(feed);
        self.run.control.wake.notify_one();
        Ok(ticket)
    }

    /// 仅调仓算法可读取目标执行进度。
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
        let quote = self
            .run
            .engine
            .quotes
            .get(self.symbol())
            .ok_or_else(|| Error::unavailable("执行缺少行情快照"))?;
        let order = decide(
            super::planning::algorithm(&self.run, self.symbol())?,
            &quote.payload(),
        )?;
        let ticket = self
            .feed
            .lock()
            .unwrap()
            .request(Intent::Submit(order), None, Some(quote))?;
        self.run.control.wake.notify_one();
        Ok(ticket)
    }

    pub fn cancel(&self, handle: u64, deadline: f64) -> Result<u64> {
        let ticket =
            self.feed
                .lock()
                .unwrap()
                .request(Intent::Cancel(handle), Some(deadline), None)?;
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
    fn respond(&self, cmd: &Command, response: Response) -> Result<()> {
        let _trace = crate::runtime::trace::observe(self.engine.trace_leg(cmd.leg));
        let launch = matches!(cmd.action, Action::Launch);
        if launch {
            self.broker.host.streams.remove(&cmd.symbol, cmd.leg);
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
                self.broker.account()?.route_bases(self, candidates)?;
                let driver = self.engine.driver();
                if let Ok(account) = self.broker.account() {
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
    fn prepare_reduction(&self, symbol: &str, id: &str) -> Result<()> {
        let model = self.broker.state()?.parameter_model;
        let config = serde_json::json!({"method":"SINGLE-MAKER","params":{"price_strategy":"ACTIVE","close_order_type":"LIMIT"}});
        if self
            .algorithms
            .prepare(symbol, &config, &self.session.identity.broker_type, &model)?
        {
            return Err(Error::invalid("减仓不能使用行权算法"));
        }
        let mut plans = self.strategies.lock().unwrap();
        let plan = plans
            .get_mut(symbol)
            .ok_or_else(|| Error::internal("减仓合约缺少执行规则"))?;
        plan.reduction_id = Some(id.into());
        plan.previous_algorithm = Some(std::mem::replace(&mut plan.name, "SINGLE-MAKER".into()));
        Ok(())
    }

    fn advance(&self) -> Result<(axile_accounting::engine::Batch, bool)> {
        let _trace = crate::runtime::trace::observe(self.engine.owner);
        let mut driver = self.engine.driver();
        let mut book = self.engine.ledger.lock();
        if book.execution() != Some(&self.key) {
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
                run.respond(&cmd, reply)?;
            }
            while let Some(done) = workers.try_join_next() {
                let (cmd, reply) = done?;
                run.discard(cmd.ticket);
                run.respond(&cmd, reply)?;
            }
            let (batch, activity_changed) = run.advance()?;
            if activity_changed {
                account.activity_changed();
            }
            for leg in batch.interrupts {
                run.algorithms.interrupt(leg)?;
            }
            // A plugin can wake the account without producing a ledger notice.
            run.algorithms.deliver(batch.completed)?;
            for cmd in batch.commands {
                let cmd = Arc::new(cmd);
                if matches!(cmd.action, Action::Launch) {
                    run.trace_owner(cmd.leg);
                    let api = run.engine.driver().trading_api(&run.key, cmd.leg)?;
                    if let Some(id) = &api.owner().request_id {
                        if let Err(e) = run.prepare_reduction(&cmd.symbol, id) {
                            run.respond(&cmd, Response::Failed(e.clone(), Failure::from(&e)))?;
                            run.control.wake.notify_one();
                            continue;
                        }
                    }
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
                    workers.spawn_blocking(crate::runtime::trace::Operation::capture(move || {
                        let reply = super::dispatch::with_command(
                            &run.session.identity.instance_id,
                            &run.engine,
                            &cmd,
                            || super::commands::perform(&run, &cmd),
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
                    run.respond(&cmd,reply)?;
                }
                _=Counters::wait(&run.control.wake,&run.control.clock,batch.wake)=>()
            }
        }
    }
}

pub(super) fn drive(
    account: &Account,
    key: &str,
    control: Arc<Control>,
    start: impl Into<ExecutionMode>,
    inputs: Inputs,
) -> Result<Value> {
    let session = account
        .risk
        .primary()
        .ok_or_else(|| Error::internal("缺少账户额度"))?;
    let broker = account.broker()?;
    let market_stream = account.simulation_stream();
    let algorithms = (account.strategy.algorithms)();
    let mut start = start.into();
    let mut strategies = HashMap::new();
    if let ExecutionMode::Direct(specs) = &mut start {
        let keys = specs.iter().map(|s| s.symbol.clone()).collect::<Vec<_>>();
        let mut instruments = broker.specs(&keys)?;
        let model = broker.state()?.parameter_model;
        let config = &inputs.algorithm;
        let name = config["method"]
            .as_str()
            .ok_or_else(|| Error::invalid("缺少自主策略名称"))?;
        for spec in specs {
            let symbol = &spec.symbol;
            if !super::planning::allows(
                &inputs.deadlines,
                symbol,
                control.clock.time_us() as f64 / 1e6,
            ) {
                return Err(Error::invalid(format!("{symbol} 不在交易时段")));
            }
            let instrument = instruments.remove(symbol);
            let rules = &mut spec.rules;
            rules.offset = model == "offset";
            rules.dual = model == "position_side";
            rules.stock = account.instrument_kind() == "stock";
            if let Some(row) = &instrument {
                rules.tick = Some(row.tick);
            }
            let rule = super::pricing::rules(inputs.trade_rules.get(symbol), true);
            let cap = super::pricing::order_cap(&rule["max_single_order_size"])?;
            super::planning::apply_bounds(
                symbol,
                rules,
                instrument.as_ref(),
                cap,
                &inputs.futures_close_policy,
            )?;
            if algorithms.prepare(symbol, config, &session.identity.broker_type, &model)? {
                return Err(Error::invalid("自主交易不支持行权"));
            }
            strategies.insert(
                symbol.clone(),
                AlgorithmState {
                    name: name.into(),
                    tick: rules.tick,
                    instrument: instrument.map(|row| (row, cap)),
                    ..Default::default()
                },
            );
        }
    }
    let engine = Executor::start(
        account,
        broker.host.quotes.clone(),
        &session,
        key,
        control.deadline(),
        start,
    )?;
    let run = Arc::new(Run {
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
    });
    let engine = &run.engine;
    *run.control.executor.lock().unwrap() = Arc::downgrade(engine);
    run.trace_owner(engine.owner);
    engine.risk.lock().unwrap().executor = Some(run.control.wake.clone());
    let outcome = account.runtime.block_on(async {
        let mut workers = JoinSet::new();
        let result = Run::process(&run, account, &mut workers).await;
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
    if engine.driver().has_subscription() {
        run.broker.host.streams.clear();
        let result = account.set_execution_symbols(&[]);
        account.conditional.wake.notify_one();
        if result.is_err() {
            // @trace 结束执行行情订阅失败
            trace!();
        }
    }
    let (summary, assets) = {
        let mut driver = engine.driver();
        {
            let mut risk = engine.risk.lock().unwrap();
            risk.executor = None;
            driver.release_queued(&mut risk.flow);
            risk.signal_next(run.control.clock.ms());
        }
        outcome?;
        closed?;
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
