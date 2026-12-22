//! 账户的阻塞工作线程推进引擎。插件只接收命令和完成通知，不参与定时和额度调度。
#[cfg(feature = "python")]
use super::{algorithm::ResolvedAlgorithm, context::Leg};
use super::{executor::Executor, planning::Inputs, Control};
use crate::runtime::{
    quota::{counters::Counters, session::Session},
    Account, Error, Result,
};
use axile_accounting::engine::{Action, Command, Failure, Reply, Start};
#[cfg(feature = "python")]
use pyo3::{prelude::*, sync::PyOnceLock};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::task::JoinSet;

#[cfg(feature = "python")]
type Handle = Arc<Py<Run>>;
#[cfg(not(feature = "python"))]
type Handle = Arc<Run>;

pub(super) struct AlgorithmState {
    pub name: String,
    #[cfg(feature = "python")]
    pub memory: Py<pyo3::types::PyDict>,
    pub initial: Option<super::price::PriceData>,
    pub reference: Option<super::price::PriceData>,
    pub conversion: Option<Box<axile_accounting::assets::Conversion>>,
    pub rejection: Option<axile_accounting::sizing::Sizing>,
    #[cfg(feature = "python")]
    pub algorithm: Option<Arc<ResolvedAlgorithm>>,
    pub option: Option<(String, String)>,
    pub tick: Option<f64>,
    pub instrument: Option<(crate::pb::Instrument, Option<u64>)>,
}

pub(super) struct Snapshot(pub axile_accounting::assets::BasisRow);
pub(crate) enum Response {
    Success(Reply),
    Failed(Error, Failure),
    Fatal(Error),
}
#[cfg_attr(feature = "python", pyclass(frozen))]
pub(super) struct Run {
    pub broker: Arc<crate::runtime::broker::Broker>,
    pub key: String,
    pub engine: Arc<Executor>,
    pub inputs: Inputs,
    pub control: Arc<Control>,
    pub session: Session,
    pub(super) completed: Mutex<Vec<(Arc<Command>, Response)>>,
    pub snapshot: Mutex<Snapshot>,
    #[cfg(feature = "python")]
    pub algorithms: Mutex<HashMap<Value, Arc<ResolvedAlgorithm>>>,
    #[cfg(feature = "python")]
    pub rule_views: Py<pyo3::types::PyDict>,
    pub strategies: Mutex<HashMap<String, AlgorithmState>>,
    #[cfg(feature = "python")]
    pub legs: Mutex<HashMap<u64, Py<Leg>>>,
    #[cfg(feature = "python")]
    pub(super) runner: PyOnceLock<Py<PyAny>>,
    #[cfg(not(feature = "python"))]
    pub(super) intents: Mutex<HashMap<u64, Arc<Command>>>,
}
impl Run {
    pub fn complete(&self, cmd: Arc<Command>, reply: Response) {
        self.completed.lock().unwrap().push((cmd, reply));
        self.control.wake.notify_one();
    }
    pub fn checkpoint(&self) -> Result<()> {
        self.engine
            .ledger
            .read(|book| self.control.checkpoint(book.interruption()))
    }
    fn respond(&self, cmd: &Command, response: Response) -> Result<()> {
        let mut driver = self.engine.driver();
        let mut book = self.engine.ledger.lock();
        let mut risk = self.engine.risk.lock().unwrap();
        let launch = matches!(cmd.action, Action::Launch);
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
                &mut risk.0,
                &self.key,
                cmd,
                reply,
                self.control.clock.monotonic(),
            )?;
        }
        Ok(())
    }
    fn advance(&self) -> Result<axile_accounting::engine::Batch> {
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
        let batch = driver.advance(&mut book, &mut risk.0, &self.key, clock.monotonic(), ms)?;
        if let Some(event) = risk.0.quota.next(ms).and_then(|id| risk.2.get(&id)) {
            event.notify_one();
        }
        Ok(batch)
    }
    fn discard(&self, ticket: u64) {
        let mut driver = self.engine.driver();
        let mut risk = self.engine.risk.lock().unwrap();
        let next = driver.discard_operation(&mut risk.0, ticket, self.control.clock.ms());
        risk.signal(next);
    }
    async fn process(
        handle: &Handle,
        account: &Account,
        workers: &mut JoinSet<(Arc<Command>, Response)>,
    ) -> Result<()> {
        let run = handle.get();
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
            let batch = run.advance()?;
            if !batch.completed.is_empty() {
                Self::deliver(handle, batch.completed)?;
            }
            for cmd in batch.commands {
                let cmd = Arc::new(cmd);
                if matches!(cmd.action, Action::Launch) {
                    Self::launch(handle, cmd)?;
                } else {
                    if matches!(cmd.action, Action::Subscribe(_)) {
                        account.progress(&run.key, "executing");
                    }
                    let worker = handle.clone();
                    workers.spawn_blocking(move || {
                        let run = worker.get();
                        let reply = super::dispatch::with_command(
                            &run.session.identity.instance_id,
                            &run.engine,
                            &cmd,
                            || super::commands::perform(run, &run.broker, &cmd),
                        );
                        (cmd, reply)
                    });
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
    start: Start,
    inputs: Inputs,
) -> Result<Value> {
    let session = account
        .risk
        .primary()
        .ok_or_else(|| Error::internal("缺少账户额度"))?;
    let limit = account.descriptor()["max_parallel_symbols"]
        .as_u64()
        .map(|n| n as usize);
    let n = (std::thread::available_parallelism().map_or(1, usize::from) * 4).clamp(8, 32);
    let engine = Executor::start(
        account,
        session.risk.clone(),
        key,
        control.deadline(),
        (account.descriptor()["check_orders"] == true, true),
        limit.map_or(n, |v| v.min(n)),
        start,
        session.identity.instance_id.clone(),
    )?;
    let snapshot = Snapshot(account.ledger.assets(None, Some(key))?);
    let run = Run {
        broker: account.broker()?,
        key: key.into(),
        engine: Arc::new(engine),
        inputs,
        session,
        control,
        completed: Default::default(),
        snapshot: Mutex::new(snapshot),
        strategies: Default::default(),
        #[cfg(feature = "python")]
        algorithms: Default::default(),
        #[cfg(feature = "python")]
        rule_views: Python::attach(|py| pyo3::types::PyDict::new(py).unbind()),
        #[cfg(feature = "python")]
        legs: Default::default(),
        #[cfg(feature = "python")]
        runner: PyOnceLock::new(),
        #[cfg(not(feature = "python"))]
        intents: Default::default(),
    };
    #[cfg(feature = "python")]
    let handle = Arc::new(Python::attach(|py| Py::new(py, run))?);
    #[cfg(not(feature = "python"))]
    let handle = Arc::new(run);
    let run = handle.get();
    let engine = &run.engine;
    engine.risk.lock().unwrap().3 = Some(run.control.wake.clone());
    let outcome = tokio::runtime::Handle::current().block_on(async {
        let mut workers = JoinSet::new();
        let result = Run::process(&handle, account, &mut workers).await;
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
    let closed = run.close();
    let summary = {
        let mut driver = engine.driver();
        {
            let mut risk = engine.risk.lock().unwrap();
            risk.3 = None;
            driver.release_queued(&mut risk.0);
        }
        outcome?;
        closed?;
        driver.engine_results(&engine.ledger.lock(), key)?
    };
    super::output::result(run, summary)
}
