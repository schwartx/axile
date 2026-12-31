//! 单品种数量增量实验。调用方推进时钟并提交回报，规划、额度与核清复用账户引擎。
use super::{algorithm_error, error, views, PyOrderState, PyProgress, PyTrade};
use crate::bindings::ledger::{facts::PyOrder, Ledger, StandaloneReports};
use axile_accounting::{
    control::{ControlSession, Risk},
    engine::{
        Action, Cleanup, Command, Condition, Driver, Intent, Plan, QuoteRequest, Reply, Rules,
        Start, Watch,
    },
};
use pyo3::{
    exceptions::{PyRuntimeError, PyValueError},
    prelude::*,
};

const RUN: &str = "sim";
type Receipt = (&'static str, u64, Option<PyTrade>);
type Failure = (String, String, bool, Option<f64>);
type Notice = (u64, Receipt, Option<Failure>);

#[pyclass(module = "axile.shared._native._trading")]
pub(super) struct StandaloneExecution {
    driver: Driver,
    ledger: Ledger,
    risk: Risk,
    leg: u64,
    step: f64,
    tick: f64,
    pending: Option<Command>,
    plan: Option<Arc<native::Plan>>,
    task: Option<std::sync::Mutex<Task>>,
}

#[pymethods]
impl StandaloneExecution {
    #[new]
    fn new(
        reports: &StandaloneReports,
        policy: &Bound<'_, PyAny>,
        symbol: String,
        delta: f64,
        step: f64,
        tick: f64,
        deadline: f64,
    ) -> PyResult<Self> {
        let mut risk = Risk::default();
        let session =
            ControlSession::from_policy(axile_storage::flow_input(policy)?, "algorithm".into())
                .map_err(error)?;
        risk.controls.insert(RUN.into(), session);
        let ledger = reports.ledger.clone();
        let mut input = axile_accounting::engine::Input::default();
        input.0.push((symbol, delta));
        let start = Start {
            targets: input.into(),
            clearing: false,
        };
        let driver = Driver::start_engine(
            &mut ledger.lock(),
            &risk,
            RUN,
            Some(deadline),
            true,
            1,
            start,
            RUN.into(),
        )
        .map_err(error)?;
        Ok(Self {
            driver,
            ledger,
            risk,
            leg: 0,
            step,
            tick,
            pending: None,
            plan: None,
            task: None,
        })
    }

    fn select_plugin(&mut self, config: &str) -> PyResult<Option<String>> {
        if self.leg != 0 {
            return Err(PyRuntimeError::new_err("执行中禁止切换插件"));
        }
        let value =
            serde_json::from_str(config).map_err(|e| PyValueError::new_err(e.to_string()))?;
        self.plan = native::Plan::resolve(&value, "sim", "directional").map_err(to_py)?;
        Ok(self.plan.as_ref().map(|p| p.identity.to_string()))
    }
    fn stop_plugin(&mut self, ctx: &Bound<'_, PyAny>) {
        if let Some(task) = self.task.take() {
            task.into_inner().unwrap().stop(&mut Replay {
                engine: self,
                ctx,
                now: 0.,
            });
        }
        self.plan = None;
    }

    fn plugin_step(&mut self, ctx: &Bound<'_, PyAny>, now: f64) -> PyResult<()> {
        let mut task = if let Some(task) = self.task.take() {
            task.into_inner().unwrap()
        } else {
            let plan = self
                .plan
                .take()
                .ok_or_else(|| PyRuntimeError::new_err("插件尚未选择或已启动"))?;
            let symbol = ctx.getattr("symbol")?.extract::<String>()?;
            Task::start(plan, &symbol, b"{}", self.tick, self.progress()?.row).map_err(to_py)?
        };
        let result = task
            .drive(&mut Replay {
                engine: self,
                ctx,
                now,
            })
            .map_err(to_py)?;
        ctx.call_method1("_plugin_memory", (task.memory.to_string(),))?;
        match result {
            Yield::Pending => self.task = Some(std::sync::Mutex::new(task)),
            Yield::Finished(issue) => self
                .driver
                .strategy_finished(RUN, self.leg, issue)
                .map_err(error)?,
        }
        Ok(())
    }
    fn advance(&mut self, py: Python<'_>, now: f64, ms: i64) -> PyResult<(Vec<Notice>, Py<PyAny>)> {
        let mut book = self.ledger.lock();
        let mut notices = Vec::new();
        loop {
            let batch = self
                .driver
                .advance(&mut book, &mut self.risk, RUN, now, ms)
                .map_err(error)?;
            for n in batch.completed {
                if let Some(task) = self.task.as_mut() {
                    task.get_mut().unwrap().complete(&n).map_err(to_py)?;
                }
                notices.push((
                    n.ticket,
                    (n.status, n.handle, n.trade.map(PyTrade::from)),
                    n.error
                        .map(|f| (f.code, f.message, f.blocked, f.retry_after)),
                ));
            }
            debug_assert!(batch.commands.len() <= 1);
            let Some(cmd) = batch.commands.into_iter().next() else {
                let state = if batch.finished { "finished" } else { "wait" };
                return Ok((
                    notices,
                    (state, batch.wake).into_pyobject(py)?.into_any().unbind(),
                ));
            };
            let mut response = Reply::default();
            if matches!(&cmd.action, Action::Submit(_) | Action::Cancel(..)) {
                let allowed = self
                    .driver
                    .authorize_command(&book, &self.risk, RUN, &cmd, now, ms, None);
                if !matches!(allowed, Ok(true)) {
                    response.failure = allowed.err();
                    self.driver
                        .respond(&mut book, &mut self.risk, RUN, &cmd, response, now)
                        .map_err(error)?;
                    continue;
                }
            }
            match &cmd.action {
                Action::Plan(rows) => {
                    response.plans = Some(
                        rows.iter()
                            .map(|(symbol, ..)| Plan {
                                symbol: symbol.clone(),
                                pricing: (
                                    "units".into(),
                                    "delta".into(),
                                    0.,
                                    1.,
                                    Some(self.step),
                                    None,
                                    Default::default(),
                                    None,
                                    None,
                                ),
                                rules: Rules {
                                    step: Some(self.step),
                                    tick: Some(self.tick),
                                    ..Default::default()
                                },
                                option: false,
                            })
                            .collect(),
                    );
                }
                Action::Launch => {
                    self.leg = cmd.leg;
                    return Ok((notices, ("launch",).into_pyobject(py)?.into_any().unbind()));
                }
                Action::Stop(..) => {
                    return Ok((
                        notices,
                        ("deadline",).into_pyobject(py)?.into_any().unbind(),
                    ))
                }
                Action::Submit(sub) => {
                    if sub.market {
                        return Err(PyValueError::new_err("现金仿真只支持限价单"));
                    }
                    charge(
                        &self.driver,
                        &cmd,
                        &mut self.risk,
                        "place_order",
                        None,
                        now,
                        ms,
                    )?;
                    book.sending(&cmd.symbol, cmd.ticket, "", Some(1.))
                        .map_err(error)?;
                    let action = ("submit", cmd.ticket, sub.quantity, sub.price, sub.intent);
                    self.pending = Some(cmd);
                    return Ok((notices, action.into_pyobject(py)?.into_any().unbind()));
                }
                Action::Cancel(key, _) | Action::Cleanup(Cleanup::Cancel(key)) => {
                    if matches!(cmd.action, Action::Cancel(..)) {
                        charge(
                            &self.driver,
                            &cmd,
                            &mut self.risk,
                            "cancel_order",
                            Some(&key.1),
                            now,
                            ms,
                        )?;
                    }
                    let action = ("cancel", key.1.as_str())
                        .into_pyobject(py)?
                        .into_any()
                        .unbind();
                    self.pending = Some(cmd);
                    return Ok((notices, action));
                }
                Action::Exercise(..) | Action::QueryExercise(_) => {
                    return Err(PyValueError::new_err("现金仿真不支持行权"))
                }
                // 同步交易所已在下一步之前交付全部成交和委托。
                Action::Subscribe(_)
                | Action::CheckOrders
                | Action::QueryOrders
                | Action::RefreshCash
                | Action::Reconcile(_)
                | Action::Trades(_)
                | Action::Cleanup(_) => {}
            }
            self.driver
                .respond(&mut book, &mut self.risk, RUN, &cmd, response, now)
                .map_err(error)?;
        }
    }

    fn respond(&mut self, now: f64, id: Option<String>) -> PyResult<()> {
        let cmd = self
            .pending
            .take()
            .ok_or_else(|| PyRuntimeError::new_err("没有待确认的操作"))?;
        self.driver
            .respond(
                &mut self.ledger.lock(),
                &mut self.risk,
                RUN,
                &cmd,
                Reply {
                    id,
                    ..Default::default()
                },
                now,
            )
            .map_err(error)
    }
    fn finished(&mut self, py: Python<'_>, exc: Option<Py<PyAny>>) -> PyResult<()> {
        let issue = exc
            .map(|e| algorithm_error::failure(py, &PyErr::from_value(e.into_bound(py))))
            .transpose()?;
        self.driver
            .strategy_finished(RUN, self.leg, issue)
            .map_err(error)
    }
    fn submit(&mut self, order: QuoteRequest, deadline: Option<f64>) -> PyResult<u64> {
        self.request(Intent::Submit(order), deadline)
    }
    fn replace(&mut self, handle: u64, order: QuoteRequest, deadline: f64) -> PyResult<u64> {
        self.request(Intent::Replace(handle, order), Some(deadline))
    }
    fn cancel(&mut self, handle: u64, replace: bool, deadline: f64) -> PyResult<u64> {
        self.request(
            if replace {
                Intent::PrepareReplace(handle)
            } else {
                Intent::Cancel(handle)
            },
            Some(deadline),
        )
    }
    fn watch(
        &mut self,
        now: f64,
        kind: &str,
        deadline: Option<f64>,
        handle: u64,
        quote: Option<bool>,
    ) -> PyResult<(u64, Option<Receipt>)> {
        let condition = match kind {
            "order" => Condition::Order(handle, quote),
            "quote" => Condition::Quote(quote.unwrap_or_default()),
            "trade" => Condition::Trade,
            "until" => Condition::Until,
            _ => return Err(PyValueError::new_err("无效等待条件")),
        };
        match self
            .driver
            .watch(
                &mut self.ledger.lock(),
                RUN,
                self.leg,
                condition,
                deadline,
                Some(now),
            )
            .map_err(error)?
        {
            Watch::Ready(status, t) => Ok((0, Some((status, 0, t.map(|t| PyTrade::from(*t)))))),
            Watch::Pending(id) => Ok((id, None)),
        }
    }
    fn withdraw(&mut self, ticket: u64) {
        self.driver.withdraw(RUN, self.leg, ticket);
    }
    fn quote(&mut self) {
        self.driver.market_event(RUN, self.leg, false);
    }
    fn progress(&self) -> PyResult<PyProgress> {
        self.driver
            .strategy_position(&self.ledger.lock(), RUN, self.leg)
            .map(|row| PyProgress { row })
            .map_err(error)
    }
    fn orders(&self) -> PyResult<Vec<u64>> {
        self.driver
            .strategy_orders(&self.ledger.lock(), RUN, self.leg)
            .map_err(error)
    }
    fn order(&self, handle: u64) -> PyResult<PyOrderState> {
        self.driver
            .strategy_order(&self.ledger.lock(), RUN, self.leg, handle)
            .map(|row| PyOrderState { row })
            .map_err(error)
    }
    fn trades(&self, handle: Option<u64>) -> PyResult<Vec<PyTrade>> {
        self.driver
            .strategy_trades(&self.ledger.lock(), RUN, self.leg, handle)
            .map(views)
            .map_err(error)
    }
    fn result(
        &self,
    ) -> PyResult<(
        &'static str,
        (
            Option<f64>,
            Option<f64>,
            Option<f64>,
            Option<f64>,
            Option<bool>,
        ),
        Option<(String, String)>,
        Vec<PyOrder>,
    )> {
        let mut rows = self
            .driver
            .engine_results(&self.ledger.lock(), RUN)
            .map_err(error)?
            .rows;
        let ((_, status, qty, issue, orders), _, _) = rows
            .pop()
            .ok_or_else(|| PyRuntimeError::new_err("缺少执行结果"))?;
        Ok((status, qty, issue, views(orders)))
    }
}

impl StandaloneExecution {
    fn request(&mut self, intent: Intent, deadline: Option<f64>) -> PyResult<u64> {
        self.driver
            .request(&mut self.ledger.lock(), RUN, self.leg, intent, deadline)
            .map_err(error)
    }
}

fn charge(
    driver: &Driver,
    cmd: &Command,
    risk: &mut Risk,
    op: &str,
    order: Option<&str>,
    now: f64,
    ms: i64,
) -> PyResult<()> {
    let symbol = Some(cmd.symbol.as_str());
    let (_, _, reserved) = driver
        .authorize_request(cmd, RUN, false, symbol, Some(cmd.ticket), order)
        .map_err(error)?;
    let ticket = reserved.ok_or_else(|| PyRuntimeError::new_err("操作未获额度"))?;
    let index = risk
        .claim_operation(RUN, ticket, op, symbol, "algorithm", order, ms, now)
        .map_err(error)?;
    let session = risk.controls.get_mut(RUN).unwrap();
    risk.quota.confirm(session, index, ms, now).map_err(error)?;
    session.outcome(index, false, None).map_err(error)
}

use crate::bindings::error::{from_py, to_py};
use axile_accounting::engine::{OrderView, PositionView};
use axile_core::runtime::{
    execution::native::{
        self,
        abi::Request,
        task::{self, Execution, Task, Yield},
    },
    price::PriceData,
    Result as HostResult,
};
use std::sync::Arc;

struct Replay<'a, 'py> {
    engine: &'a mut StandaloneExecution,
    ctx: &'a Bound<'py, PyAny>,
    now: f64,
}
impl Execution for Replay<'_, '_> {
    fn now(&self) -> f64 {
        self.now
    }
    fn position(&self) -> HostResult<PositionView> {
        let x = &self.engine;
        Ok(x.driver.strategy_position(&x.ledger.lock(), RUN, x.leg)?)
    }
    fn order(&self, h: u64) -> HostResult<OrderView> {
        let x = &self.engine;
        Ok(x.driver.strategy_order(&x.ledger.lock(), RUN, x.leg, h)?)
    }
    fn orders(&self) -> HostResult<Vec<u64>> {
        let x = &self.engine;
        Ok(x.driver.strategy_orders(&x.ledger.lock(), RUN, x.leg)?)
    }
    fn trades(&self, h: Option<u64>) -> HostResult<Vec<axile_accounting::activity::TradeRow>> {
        let x = &self.engine;
        Ok(x.driver.strategy_trades(&x.ledger.lock(), RUN, x.leg, h)?)
    }
    fn open_stream(&mut self) -> HostResult<u64> {
        self.ctx
            .call_method0("_open_stream")
            .and_then(|x| x.extract())
            .map_err(from_py)
    }
    fn close_stream(&mut self, id: u64) -> HostResult<()> {
        self.ctx
            .call_method1("_close_stream", (id,))
            .map(drop)
            .map_err(from_py)
    }
    fn pop_quote(&mut self, id: u64) -> HostResult<PriceData> {
        self.ctx
            .call_method1("_pop_quote", (id,))
            .and_then(|x| Ok(x.extract::<super::price::PriceData>()?))
            .map(|x| x.0)
            .map_err(from_py)
    }
    fn volume(&mut self) -> HostResult<f64> {
        self.ctx
            .getattr("market_volume")
            .and_then(|x| x.extract())
            .map_err(from_py)
    }
    fn quote(&mut self) -> HostResult<PriceData> {
        self.ctx
            .call_method0("_latest")
            .and_then(|q| Ok(q.extract::<super::price::PriceData>()?))
            .map(|q| q.0)
            .map_err(|e| {
                axile_core::runtime::Error::blocked("COMMON.MARKET_DATA.UNAVAILABLE", e.to_string())
            })
    }
    fn send(
        &mut self,
        intent: Intent,
        deadline: Option<f64>,
        q: Option<PriceData>,
    ) -> HostResult<u64> {
        if matches!(
            &intent,
            Intent::Submit((_, _, true, _)) | Intent::Replace(_, (_, _, true, _))
        ) {
            return Err(axile_core::runtime::Error::unsupported(
                "现金仿真只支持限价单",
            ));
        }
        let x = &mut self.engine;
        let ticket = x
            .driver
            .request(&mut x.ledger.lock(), RUN, x.leg, intent, deadline)?;
        if let Some(q) = q {
            self.ctx
                .getattr("evidence")
                .and_then(|d| d.set_item(ticket, super::price::PriceData::from(q)))
                .map_err(from_py)?;
        }
        Ok(ticket)
    }
    fn withdraw(&mut self, ticket: u64) {
        self.engine.withdraw(ticket);
        let _ = self.ctx.call_method1("_forget", (ticket,));
    }
    fn watch(&mut self, r: &Request) -> HostResult<Watch> {
        let unread = self
            .ctx
            .call_method1("_unread", (r.stream,))
            .and_then(|x| x.extract())
            .map_err(from_py)?;
        let x = &mut self.engine;
        Ok(x.driver.watch(
            &mut x.ledger.lock(),
            RUN,
            x.leg,
            task::condition(r, unread),
            r.deadline(),
            Some(self.now),
        )?)
    }
}
