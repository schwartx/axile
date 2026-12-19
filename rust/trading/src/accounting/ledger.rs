//! Python 仅负责参数提取与错误类型映射。
use super::engine::{
    answer, failure, Answer, ErrorRow, Notification, PyCommand, PyOrderState, PyProgress,
    PyQuantities,
};
use super::{
    assets::{PyAssets, PyPosition},
    facts::{PyOrder, PyTrade},
};
use axile_accounting::channels::{
    BalanceUpdate, TerminalContext, WalletDetail, WalletFunds, WalletSnapshot,
};
use axile_accounting::control::{
    AuditRow, Bucket, ControlSession, Hit, Progress, QueueRow, Quota, Window,
};
use axile_accounting::engine::{self, Intent};
use axile_accounting::execution::Positions;
use axile_accounting::session::OrderMetadata;
use axile_accounting::sizing::Specification;
use axile_accounting::valuation;
use axile_accounting::{
    activity::{Failure, Query},
    assets,
    resident::*,
    WalletRow,
};
use pyo3::types::PyDict;
use pyo3::{
    exceptions::{PyRuntimeError, PyValueError},
    prelude::*,
};
use std::collections::{HashMap, HashSet};

type PyOrderMetadata = (
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Py<PyAny>,
);

fn order_metadata(py: Python<'_>, row: &OrderMetadata) -> PyOrderMetadata {
    (
        row.execution_id.clone(),
        row.intent_id.clone(),
        row.parent_order_id.clone(),
        row.position_side.clone(),
        row.context
            .downcast_ref::<Py<PyAny>>()
            .unwrap()
            .clone_ref(py),
    )
}

// 公共端点按网络出口共享限流，账户签名请求仍使用 Resident。
#[pyclass(name = "PublicRequests", module = "axile.server._native._trading")]
#[derive(Default)]
pub(super) struct PublicRequests(Quota);
#[pymethods]
impl PublicRequests {
    #[new]
    fn new() -> Self {
        Self::default()
    }
    fn available(&self, now: i64) -> bool {
        self.0.restricted_until(now).is_none()
    }
    #[pyo3(signature=(kind,now,deadline))]
    fn limited(&mut self, kind: &str, now: i64, deadline: Option<i64>) -> PyResult<Option<i64>> {
        self.0.feedback(kind, now, deadline).map_err(error)?;
        Ok(self.0.restricted_until(now))
    }
}
#[path = "projection.rs"]
mod projection;
use projection::*;
type Advance = (
    Vec<PyCommand>,
    Vec<Notification>,
    Option<f64>,
    bool,
    Option<u64>,
);

fn views<T, V: From<T>>(rows: Vec<T>) -> Vec<V> {
    rows.into_iter().map(V::from).collect()
}

pub(super) fn error(e: Error) -> PyErr {
    match e {
        Error::Invalid(s) => PyValueError::new_err(s),
        Error::Runtime(s) => PyRuntimeError::new_err(s),
    }
}

// PyErr 延迟到归还账本借用后再构造 Python 异常。不能在这里触发可能释放 GIL 的异常归一化。
pyo3::create_exception!(_trading, LedgerCommandError, PyRuntimeError);

fn command_error(e: Error) -> PyErr {
    let f = engine::Failure::from(e);
    LedgerCommandError::new_err((f.message, f.code, f.retry_after))
}

#[pyclass(name = "AccountLedger", module = "axile.server._native._trading")]
pub(super) struct PyLedger(
    pub(super) Resident,
    HashMap<String, Projection>,
    pub(super) Option<super::replay::Binding>,
);

#[derive(FromPyObject)]
#[pyo3(from_item_all)]
struct Baseline {
    #[pyo3(default)]
    incomplete: bool,
    control_date: String,
    counters: Vec<Counter>,
    recent_allowed: Vec<Allowed>,
}
#[derive(FromPyObject)]
#[pyo3(from_item_all)]
struct Counter {
    symbol: Option<String>,
    bucket_type: String,
    bucket_start: String,
    operation: String,
    delta_count: i64,
}
#[derive(FromPyObject)]
#[pyo3(from_item_all)]
struct Allowed {
    symbol: Option<String>,
    operation: String,
    occurred_at_ms: i64,
}
impl Baseline {
    fn restore(self, quota: &mut Quota, window: &Window) {
        let date = self.control_date;
        let counts = self
            .counters
            .into_iter()
            .filter(|row| {
                date == window.0 && (row.bucket_type == "day" || row.bucket_start == window.2)
            })
            .map(|row| {
                (
                    (
                        date.clone(),
                        row.symbol,
                        row.bucket_type,
                        row.bucket_start,
                        row.operation,
                    ),
                    row.delta_count,
                )
            });
        let recent = self
            .recent_allowed
            .into_iter()
            .map(|row| ((row.symbol, row.operation), row.occurred_at_ms));
        quota.load(counts, recent);
    }
}

#[derive(FromPyObject)]
enum FillTerms {
    #[pyo3(transparent)]
    Instrument((Option<f64>, bool, bool)),
    #[pyo3(transparent)]
    Wallet(String),
}

#[derive(FromPyObject, IntoPyObject)]
enum ClientReport {
    #[pyo3(transparent)]
    Order(Py<PyOrder>),
    #[pyo3(transparent)]
    Trade(Py<PyTrade>),
}

type TerminalTask = (PyOrder, Py<PyAny>);
type Effects = (Option<bool>, Option<Vec<TerminalTask>>);
type Confirmation = (bool, Option<PyOrder>, bool, Effects);

fn terminal_context(output: &TerminalContext) -> &Py<PyAny> {
    output.downcast_ref::<Py<PyAny>>().unwrap()
}

fn ctp_operation(name: &str, action: Option<&str>) -> PyResult<&'static str> {
    Ok(match name {
        "ReqAuthenticate" => "authenticate",
        "ReqUserLogin" => "trader_login",
        "ReqSettlementInfoConfirm" => "confirm_settlement",
        "ReqOrderAction" => "cancel_order_ctp",
        "ReqQryInstrument" => "query_instruments",
        "ReqQryInstrumentCommissionRate" => "query_commission_rates",
        "ReqQryInstrumentMarginRate" | "ReqQryExchangeMarginRate" => "query_margin_rates",
        "ReqQryTradingAccount" | "ReqQryTransferSerial" => "query_account",
        "ReqQryInvestorPosition" => "query_positions",
        "ReqQryDepthMarketData" => "query_depth_market_data",
        "ReqQryOrder" => "query_orders",
        "ReqQryTrade" => "ctp_query_trades",
        "ReqQrySettlementInfoConfirm" => "query_settlement_status",
        "ReqQrySettlementInfo" => "query_settlement_info",
        "ReqOptionSelfCloseInsert" => "option_self_close",
        "ReqOptionSelfCloseAction" => "cancel_option_self_close",
        "ReqExecOrderInsert" if action == Some("exercise") => "option_exercise",
        "ReqExecOrderInsert" if action == Some("abandon") => "option_abandon",
        "ReqExecOrderAction" if action == Some("exercise") => "cancel_option_exercise",
        "ReqExecOrderAction" if action == Some("abandon") => "cancel_option_abandon",
        _ => return Err(PyValueError::new_err(format!("未知 CTP 指令: {name}"))),
    })
}

impl PyLedger {
    fn capture_assets(&self, py: Python<'_>) {
        if self.2.is_some() {
            if let Ok(view) = self.0.read_assets(None, self.0.execution()) {
                self.capture(py, None, |c| c.assets(view));
            }
        }
    }
    fn current_order(&self, row: &PyOrder) -> Option<PyOrder> {
        let key = &row.row.0;
        let current = self.0.session.get(key)?;
        Some(PyOrder {
            row: current.row(key),
            execution_id: row.execution_id.clone(),
        })
    }
    fn capture_order(&self, py: Python<'_>, row: &PyOrder, phase: &'static str) {
        self.capture(py, None, |c| {
            c.order(self.current_order(row).as_ref().unwrap_or(row), phase)
        });
    }

    // Python 提供时钟和 I/O 唤醒对象；等待、回调时没有 PyLedger 借用。
    fn authorize(
        slf: &Bound<'_, Self>,
        io: &Bound<'_, PyAny>,
        id: &str,
        request: (Option<u64>, String, Option<String>, Option<String>),
        source: &str,
        deadlines: Vec<f64>,
        cmd: Option<&PyCommand>,
        checkpoint: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<(usize, Option<Hit>)> {
        let (command, op, symbol, order) = request;
        let (deadline, cleanup) = slf
            .try_borrow()?
            .0
            .request_budget(cmd.map(|c| &c.0), id, &op, symbol.as_deref(), deadlines)
            .map_err(error)?;
        let clock = io.getattr("wait_clock")?;
        let wall = || io.call_method0("_now_ms")?.extract::<i64>();
        let now = || clock.call_method0("monotonic")?.extract::<f64>();
        let start = wall()?;
        let key = slf
            .try_borrow_mut()?
            .0
            .enqueue_operation(
                id,
                command,
                &op,
                symbol.as_deref(),
                order.as_deref(),
                start,
                deadline,
            )
            .map_err(error)?;
        let mut ms = start;
        let mut listener = None;
        let result: PyResult<(usize, Option<Hit>)> = (|| {
            loop {
                if let Some(event) = &listener {
                    let event: &Bound<'_, PyAny> = event;
                    event.call_method0("clear")?;
                }
                if let Some(check) = checkpoint.filter(|_| !cleanup) {
                    check.call1((symbol.as_deref(),))?;
                }
                ms = wall()?;
                let t = now()?;
                if let Some(ticket) = command {
                    slf.try_borrow()?
                        .0
                        .operation_key(id, ticket, order.as_deref())
                        .map_err(error)?;
                }
                let progress = slf
                    .try_borrow_mut()?
                    .0
                    .progress_operation(id, key, source, order.as_deref(), ms, t)
                    .map_err(error)?;
                match progress {
                    Progress::Timeout => {
                        return Err(pyo3::exceptions::PyTimeoutError::new_err(
                            "等待账户流控额度超时",
                        ))
                    }
                    Progress::Complete(i, hit) => return Ok((i, hit)),
                    Progress::Wait(delay) => {
                        // 先注册再重读，覆盖注册期间释放额度或中断的情况。
                        let Some(event) = &listener else {
                            listener = Some(io.call_method1("_listen", (key.1,))?);
                            continue;
                        };
                        let next = slf.try_borrow()?.0.quota.next(ms);
                        io.call_method1("_signal", (next,))?;
                        if let Some(seconds) = delay {
                            let signaled = clock
                                .call_method1("event_wait", (event, seconds))?
                                .is_truthy()?;
                            if !signaled && now()? <= t && wall()? <= ms {
                                return Err(pyo3::exceptions::PyTimeoutError::new_err(
                                    "流控等待已达到时钟边界",
                                ));
                            }
                        } else {
                            event.call_method0("wait")?;
                        }
                    }
                }
            }
        })();
        let next = slf.try_borrow_mut()?.0.quota.release(key, ms);
        if listener.is_some() {
            io.call_method1("_unlisten", (key.1, next))?;
        } else if next.is_some() {
            io.call_method1("_signal", (next,))?;
        }
        result
    }
    // 发送可能切换到 SDK 专用线程，固定原始会话和收据，不再从 Python 上下文查找。
    fn send_validator<'py>(
        slf: &Bound<'py, Self>,
        io: &Bound<'_, PyAny>,
        id: String,
        index: usize,
    ) -> PyResult<Bound<'py, pyo3::types::PyCFunction>> {
        let book = slf.clone().unbind();
        let clock = io.clone().unbind();
        pyo3::types::PyCFunction::new_closure(
            slf.py(),
            None,
            None,
            move |args, _| -> PyResult<Py<PyAny>> {
                let io = clock.bind(args.py());
                let ms = io.call_method0("_now_ms")?.extract()?;
                let now = io
                    .getattr("wait_clock")?
                    .call_method0("monotonic")?
                    .extract()?;
                book.bind(args.py())
                    .try_borrow_mut()?
                    .confirm_operation(&id, index, ms, now)?;
                Ok(args.py().None())
            },
        )
    }
    fn confirm_operation(&mut self, id: &str, index: usize, ms: i64, now: f64) -> PyResult<()> {
        let b = &mut self.0;
        let session = b
            .controls
            .get_mut(id)
            .ok_or_else(|| PyRuntimeError::new_err("流控会话已结束"))?;
        b.quota.confirm(session, index, ms, now).map_err(error)
    }
    fn identify_stock(&mut self, py: Python<'_>, mut fact: ClientReport) -> PyResult<ClientReport> {
        let (symbol, id, client, exchange) = match &fact {
            ClientReport::Order(o) => {
                let (key, _, info, _) = &o.get().row;
                (
                    &key.0,
                    &key.1,
                    &info.client_order_id,
                    &info.exchange_order_id,
                )
            }
            ClientReport::Trade(t) => {
                let (key, fill, info, _) = &t.get().row;
                (
                    &key.0,
                    &fill.0,
                    &info.client_order_id,
                    &info.exchange_order_id,
                )
            }
        };
        let canonical = if client.is_empty() && exchange.is_empty() {
            id.clone()
        } else {
            self.0
                .client_order_id(symbol.clone(), client.clone(), exchange.clone())
                .map_err(error)?
        };
        let changed = canonical != *id;
        match &mut fact {
            ClientReport::Order(order) => {
                if changed {
                    let mut row = order.get().row.clone();
                    row.0 .1 = canonical;
                    let execution_id = order.get().execution_id.clone();
                    *order = Py::new(py, PyOrder { row, execution_id })?;
                }
            }
            ClientReport::Trade(trade) => {
                if changed {
                    let mut row = trade.get().row.clone();
                    row.1 .0 = canonical;
                    *trade = Py::new(py, PyTrade::from(row))?;
                }
            }
        }
        Ok(fact)
    }
    fn effects(&mut self, py: Python<'_>, before: (u64, u64, bool, usize)) -> Effects {
        for row in &self.0.session.trade_events[before.3..] {
            self.capture(py, None, |c| c.trade(row, None));
        }
        let wake = self.0.changed_since(before);
        let ready = &mut self.0.delivery.ready;
        let events = (!ready.is_empty()).then(|| {
            ready
                .drain(..)
                .map(|(row, output)| (PyOrder::from(row), terminal_context(&output).clone_ref(py)))
                .collect()
        });
        (wake, events)
    }
}

#[pymethods]
impl PyLedger {
    #[new]
    #[pyo3(signature = (started=None))]
    fn new(started: Option<String>) -> Self {
        Self(Resident::new(started), HashMap::new(), None)
    }

    #[pyo3(signature=(capture=None))]
    fn bind_replay(&mut self, py: Python<'_>, capture: Option<Py<super::replay::Capture>>) {
        self.2 = capture.map(|handle| super::replay::Binding::new(py, handle));
        if self.2.is_some() {
            self.capture_assets(py);
            for row in self.0.pending(None) {
                self.capture(py, None, |c| c.order(&PyOrder::from(row), "report"));
            }
        }
    }

    #[staticmethod]
    fn futures_scope(symbol: &str, products: Vec<(String, String)>) -> Option<String> {
        engine::futures_scope(symbol, &products)
    }
    #[pyo3(signature=(run,deadline,flags,parallel,request,control))]
    fn start_engine(
        &mut self,
        run: &str,
        deadline: Option<f64>,
        flags: (bool, bool),
        parallel: usize,
        request: &Bound<'_, PyAny>,
        control: String,
    ) -> PyResult<()> {
        self.0
            .start_engine(
                run,
                deadline,
                flags,
                parallel,
                super::request::start(request)?,
                control,
            )
            .map_err(error)
    }
    fn control_baseline(&self, day: &str, zone: &str) -> Option<bool> {
        self.0
            .quota
            .baseline
            .as_ref()
            .filter(|(date, tz, _)| date == day && tz == zone)
            .map(|(_, _, incomplete)| *incomplete)
    }
    #[pyo3(signature=(id, identity, source, policy, ms, baseline=None))]
    fn open_control(
        slf: &Bound<'_, Self>,
        id: String,
        identity: (Option<String>, String),
        source: String,
        policy: &Bound<'_, PyAny>,
        ms: i64,
        baseline: Option<Baseline>,
    ) -> PyResult<()> {
        if baseline.as_ref().is_some_and(|b| {
            b.counters
                .iter()
                .any(|r| !matches!(r.bucket_type.as_str(), "day" | "minute"))
        }) {
            return Err(PyValueError::new_err("无效额度时间桶"));
        }
        let input = policy.call_method0("flow_input")?.extract()?;
        let session = ControlSession::from_policy(input, source).map_err(error)?;
        let w = session.window(ms).map_err(error)?;
        let mut ledger = slf.try_borrow_mut()?;
        if let (Some(account), channel) = identity {
            ledger.0.quota.bind((account, channel)).map_err(error)?;
        }
        ledger.0.quota.prune(&w);
        if let Some(baseline) = baseline {
            if baseline.control_date != w.0 {
                return Err(PyValueError::new_err("额度基线已跨日，请重新准备"));
            }
            ledger.0.quota.baseline = Some((
                w.0.clone(),
                session.timezone.name().into(),
                baseline.incomplete,
            ));
            baseline.restore(&mut ledger.0.quota, &w);
        }
        ledger.1.insert(id.clone(), Projection::default());
        ledger.0.controls.insert(id, session);
        Ok(())
    }
    fn close_control(&mut self, id: &str) {
        self.1.remove(id);
        self.0.controls.remove(id);
    }
    #[pyo3(signature=(io,display=true))]
    fn control_snapshot<'py>(
        slf: &Bound<'py, Self>,
        io: &Bound<'py, PyAny>,
        display: bool,
    ) -> PyResult<Bound<'py, PyDict>> {
        let ms = io.call_method0("_now_ms")?.extract()?;
        let frame = slf.try_borrow_mut()?.snapshot_for(io, ms, display)?;
        if display {
            frame.set_item(
                "actual_policy",
                io.getattr("policy")?.call_method0("model_dump")?,
            )?;
        }
        Ok(frame)
    }
    #[staticmethod]
    fn control_history<'py>(
        policy: &Bound<'py, PyAny>,
        baseline: Baseline,
        ms: i64,
    ) -> PyResult<Vec<Bound<'py, PyDict>>> {
        history(policy, baseline, ms)
    }
    fn control_records<'py>(&self, io: &Bound<'py, PyAny>) -> PyResult<Records<'py>> {
        self.records_for(io)
    }
    fn control_wait(&self, id: &str, index: usize) -> PyResult<(i64, Vec<String>)> {
        let row = self
            .0
            .control(id)
            .map_err(error)?
            .events
            .get(&index)
            .ok_or_else(|| PyValueError::new_err("流控记录已过期"))?;
        Ok(wait_info(&row.0))
    }
    fn control_pin(&mut self, id: &str, indices: Vec<usize>, active: bool) -> PyResult<()> {
        let session = self
            .0
            .controls
            .get_mut(id)
            .ok_or_else(|| PyRuntimeError::new_err("流控会话已结束"))?;
        for index in indices {
            session.pin(index, active);
        }
        Ok(())
    }
    fn control_update<'py>(
        &mut self,
        io: &Bound<'py, PyAny>,
        index: usize,
        outcome: String,
        metadata: &Bound<'py, PyDict>,
    ) -> PyResult<Option<Bound<'py, PyDict>>> {
        self.update_for(io, index, outcome, metadata)
    }
    fn control_outcome(&mut self, id: &str, index: usize, outcome: String) -> PyResult<()> {
        self.0
            .controls
            .get_mut(id)
            .ok_or_else(|| PyRuntimeError::new_err("流控会话已结束"))?
            .outcome(index, outcome);
        Ok(())
    }
    // 只在队列取得许可后调用 SDK；阻塞、重入回调和结果投递期间不借用账本。
    #[pyo3(signature=(io, request, source, deadlines, cmd, call, metadata))]
    fn dispatch(
        slf: &Bound<'_, Self>,
        io: &Bound<'_, PyAny>,
        request: (Option<u64>, String, Option<String>, Option<String>),
        source: &str,
        deadlines: Vec<f64>,
        cmd: Option<&PyCommand>,
        call: &Bound<'_, PyAny>,
        metadata: &Bound<'_, PyDict>,
    ) -> PyResult<Py<PyAny>> {
        let id = io.getattr("instance_id")?.extract::<String>()?;
        let mut request = request;
        let native_request = request.1.starts_with("Req");
        if native_request {
            let action = metadata
                .call_method1("pop", ("option_action", slf.py().None()))?
                .extract::<Option<String>>()?;
            let operation = ctp_operation(&request.1, action.as_deref())?;
            metadata.set_item("request_name", &request.1)?;
            metadata.set_item("group", axile_accounting::control::CTP_GROUP)?;
            request.1 = operation.to_owned();
        }
        let op = request.1.clone();
        if !axile_accounting::control::operations().any(|key| key == op) {
            return Err(PyValueError::new_err(format!("未知账户指令: {op}")));
        }
        let checkpoint = io.getattr("termination_checkpoint")?;
        let (index, blocked) = Self::authorize(
            slf,
            io,
            &id,
            request,
            source,
            deadlines,
            cmd,
            (!checkpoint.is_none()).then_some(&checkpoint),
        )?;
        slf.try_borrow_mut()?
            .remember_fields(&id, index, metadata)?;
        if let Some(hit) = blocked {
            let (detail, message) = slf.try_borrow()?.blocked_for(io, &id, index, &hit)?;
            return Err(PyErr::from_value(
                io.call_method1("_blocked", (detail, message))?,
            ));
        }
        let result = (|| -> PyResult<_> {
            io.call_method1("_started", (index,))?;
            let mirror = io.getattr("counter_mirror")?;
            if !mirror.is_none() {
                // 先取出本次实际变动的累计桶，再释放账本借用。同步等待期间允许回报重入。
                let (deltas, warning) = {
                    let book = slf.try_borrow()?;
                    let session = book.0.control(&id).map_err(error)?;
                    let row = &session.events[&index];
                    let warning = if row.0 .4.is_some() {
                        Some(book.event(io, &id, session, index, row)?)
                    } else {
                        None
                    };
                    (book.deltas_for(io, &id, Some(index))?, warning)
                };
                mirror.call1((&id, deltas, warning))?;
            }
            let result = if matches!(op.as_str(), "place_order" | "cancel_order") {
                let confirm = Self::send_validator(slf, io, id.clone(), index)?;
                call.call1((confirm,))?
            } else {
                call.call0()?
            };
            if op == "place_order" && !result.is_none() {
                let order = result.getattr("order_id")?.extract::<String>()?;
                let mut book = slf.try_borrow_mut()?;
                let session = book
                    .0
                    .controls
                    .get_mut(&id)
                    .ok_or_else(|| PyRuntimeError::new_err("流控会话已结束"))?;
                session
                    .events
                    .get_mut(&index)
                    .ok_or_else(|| PyRuntimeError::new_err("流控记录已过期"))?
                    .3 = Some(order);
            }
            Ok(result.unbind())
        })();
        let outcome = match op.as_str() {
            _ if result.is_err() => "downstream_error",
            "place_order" | "cancel_order" => "submitted",
            "query_order" | "query_trades" => "fetched",
            "query_account" | "query_positions" if !native_request => "fetched",
            _ => "accepted",
        };
        slf.try_borrow_mut()?
            .control_outcome(&id, index, outcome.into())?;
        io.call_method1("_finished", (index,))?;
        result
    }
    fn check_broker_limit(&self, now: i64) -> PyResult<()> {
        if let Some(until) = self.0.quota.restricted_until(now) {
            return Err(PyRuntimeError::new_err(format!(
                "柜台限流尚未解除，到期时间 {until}"
            )));
        }
        Ok(())
    }
    fn discard_operation(&mut self, ticket: u64, ms: i64) -> Option<u64> {
        self.0.discard_operation(ticket, ms)
    }
    #[pyo3(signature=(kind,now,deadline=None))]
    fn broker_limit(&mut self, kind: &str, now: i64, deadline: Option<i64>) -> PyResult<()> {
        self.0.quota.feedback(kind, now, deadline).map_err(error)
    }

    fn advance(&mut self, run: &str, now: f64, wall: i64) -> PyResult<Advance> {
        let batch = self.0.advance(run, now, wall).map_err(error)?;
        let commands = batch.commands.into_iter().map(PyCommand).collect();
        let notices = batch
            .completed
            .into_iter()
            .map(|n| {
                (
                    n.ticket,
                    n.status,
                    n.handle,
                    n.error
                        .map(|f| (f.code, f.message, f.blocked, f.retry_after)),
                    n.trade.map(PyTrade::from),
                )
            })
            .collect();
        Ok((
            commands,
            notices,
            batch.wake,
            batch.finished,
            self.0.quota.next(wall),
        ))
    }
    fn respond(&mut self, run: &str, cmd: &PyCommand, reply: Answer, now: f64) -> PyResult<()> {
        self.0
            .respond(run, &cmd.0, answer(reply)?, now)
            .map_err(error)
    }
    fn strategy_finished(&mut self, run: &str, leg: u64, issue: Option<ErrorRow>) -> PyResult<()> {
        self.0
            .strategy_finished(run, leg, issue.map(failure))
            .map_err(error)
    }
    fn stop_engine(&mut self, run: &str, cancel: bool) -> PyResult<()> {
        self.0.stop_engine(run, cancel).map_err(error)
    }
    fn check_command(
        &self,
        run: &str,
        cmd: &PyCommand,
        now: f64,
        wall: i64,
        valuable: Option<bool>,
    ) -> PyResult<bool> {
        self.0
            .authorize_command(run, &cmd.0, now, wall, valuable)
            .map_err(|e| LedgerCommandError::new_err((e.message, e.code, e.retry_after)))
    }
    fn engine_deadline(&self, run: &str) -> PyResult<Option<f64>> {
        self.0.engine_deadline(run).map_err(error)
    }
    #[pyo3(signature=(run, strategies, assets, inputs=None))]
    fn execution_symbols(
        slf: &Bound<'_, Self>,
        run: &str,
        strategies: &Bound<'_, PyDict>,
        assets: &Bound<'_, PyAny>,
        inputs: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<(&'static str, Py<PyDict>)> {
        let summary = slf.borrow().0.engine_results(run).map_err(error)?;
        let status = summary.status;
        let assets: Py<PyAssets> = if assets.is_callable() {
            if let Some(issue) = summary.refresh_error.as_deref().filter(|s| !s.is_empty()) {
                return Err(PyRuntimeError::new_err(issue.to_owned()));
            }
            assets.call0()?.extract()?
        } else {
            assets.extract()?
        };
        Ok((
            status,
            super::output::symbols(
                summary,
                strategies,
                &mut Default::default(),
                inputs,
                &assets,
            )?,
        ))
    }
    #[allow(clippy::too_many_arguments)]
    fn stage_execution(
        slf: &Bound<'_, Self>,
        run: &str,
        request: &Bound<'_, PyDict>,
        inputs: &Bound<'_, PyAny>,
        strategies: &Bound<'_, PyDict>,
        references: &Bound<'_, PyDict>,
        assets: Py<PyAssets>,
        notification: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Py<PyAny>> {
        let summary = slf.borrow().0.engine_results(run).map_err(error)?;
        super::output::stage_summary(
            request,
            assets,
            summary,
            strategies,
            references.extract()?,
            inputs,
            notification,
        )
    }
    fn strategy_position(&self, run: &str, leg: u64) -> PyResult<PyProgress> {
        self.0
            .strategy_position(run, leg)
            .map(|row| PyProgress { row })
            .map_err(error)
    }
    fn strategy_volume(
        &mut self,
        run: &str,
        leg: u64,
        volume: Option<f64>,
        cumulative_at: Option<i64>,
    ) -> PyResult<Option<f64>> {
        self.0
            .strategy_volume(run, leg, volume, cumulative_at)
            .map_err(error)
    }
    fn strategy_orders(&self, run: &str, leg: u64) -> PyResult<Vec<u64>> {
        self.0.strategy_orders(run, leg).map_err(error)
    }
    fn strategy_trades(&self, run: &str, leg: u64, handle: Option<u64>) -> PyResult<Vec<PyTrade>> {
        self.0
            .strategy_trades(run, leg, handle)
            .map(views)
            .map_err(error)
    }
    fn strategy_order(&self, run: &str, leg: u64, handle: u64) -> PyResult<PyOrderState> {
        self.0
            .strategy_order(run, leg, handle)
            .map(|row| PyOrderState { row })
            .map_err(error)
    }
    fn withdraw(&mut self, run: &str, leg: u64, ticket: u64) {
        self.0.withdraw(run, leg, ticket)
    }
    fn request_exercise(
        &mut self,
        run: &str,
        leg: u64,
        request: (String, u64, bool, f64),
        deadline: f64,
    ) -> PyResult<u64> {
        let (action, qty, check, interval) = request;
        self.0
            .request(
                run,
                leg,
                Intent::Exercise(action, qty, check, interval),
                Some(deadline),
            )
            .map_err(error)
    }
    #[staticmethod]
    fn linear_order(
        volume: f64,
        step: f64,
        buy: bool,
        closing: bool,
    ) -> PyResult<(f64, &'static str)> {
        Ok((
            axile_accounting::sizing::quantize(volume, step).map_err(error)?,
            engine::position_side(buy, closing),
        ))
    }
    fn clear_targets(&self, include_frozen: bool) -> PyResult<(Positions, Positions)> {
        self.0.clear_targets(include_frozen).map_err(error)
    }
    fn missing_orders(&self) -> Vec<(&str, &str)> {
        self.0.missing_orders()
    }
    fn needs_fills(&self, totals: &PyTurnover) -> bool {
        self.0.needs_fills(&totals.0)
    }
    #[pyo3(signature = (message=None, started=None))]
    fn disconnect(&mut self, py: Python<'_>, message: Option<String>, started: Option<String>) {
        self.capture_invalidated(py);
        self.0.disconnect(message, started);
    }
    #[getter]
    fn execution(&self) -> Option<&str> {
        self.0.execution()
    }
    fn prepare_execution(&mut self, id: &str) -> PyResult<()> {
        self.0.prepare_execution(id).map_err(error)
    }
    fn end_execution(&mut self) {
        self.0.end_execution();
    }
    #[getter]
    fn interruption(&self) -> Option<&str> {
        self.0.interruption()
    }
    fn begin_send(&mut self, symbol: String, reservation: Option<u64>) -> PyResult<Option<String>> {
        self.0.begin_send(symbol, reservation).map_err(error)
    }
    fn end_send(&mut self, symbol: &str, execution: Option<&str>) -> bool {
        self.0.end_send(symbol, execution)
    }
    #[getter]
    fn order_version(&self) -> u64 {
        self.0.order_version()
    }
    #[getter]
    fn complete(&self) -> bool {
        self.0.complete()
    }
    #[getter]
    fn error(&self) -> Option<&str> {
        self.0.error()
    }
    #[setter]
    fn set_error(&mut self, message: Option<String>) {
        self.0.set_error(message)
    }
    fn invalidate_orders(&mut self, py: Python<'_>, message: String) {
        let version = self.0.order_version();
        self.0.invalidate_orders(message);
        if version != self.0.order_version() {
            self.capture_invalidated(py);
        }
    }
    fn idle_version(&self, reconciling: bool) -> Option<(u64, u64)> {
        self.0.idle_version(reconciling)
    }
    fn initial_execution(&self, expected: Option<&str>, portfolio: bool) -> PyResult<Option<&str>> {
        self.0.initial_execution(expected, portfolio).map_err(error)
    }
    fn execution_revision(&mut self, execution: Option<&str>) -> PyResult<u64> {
        self.0.execution_revision(execution).map_err(error)
    }
    fn require_order_session(&self, expected: Option<&str>, bound: bool) -> PyResult<()> {
        self.0.require_order_session(expected, bound).map_err(error)
    }
    fn require_execution(&self, execution: Option<&str>) -> PyResult<()> {
        self.0.require_execution(execution).map_err(error)
    }
    fn check_submission(&self, symbol: &str) -> PyResult<()> {
        self.0.check_submission(symbol).map_err(error)
    }
    fn install_assets(
        &mut self,
        py: Python<'_>,
        assets: &PyAssets,
        trading_day: Option<&str>,
        session: (Option<String>, Option<u64>),
        confirmed: Option<Vec<Py<PyTrade>>>,
        ctp: Option<PyCtpSnapshot<'_>>,
    ) -> PyResult<bool> {
        let basis = assets.basis(py, trading_day)?;
        let confirmed = confirmed.map(|fills| {
            fills
                .into_iter()
                .map(|trade| trade.get().row.clone())
                .collect()
        });
        let market = ctp.as_ref().map(|(totals, limit)| {
            (
                totals.as_ref().map(|t| &t.0),
                trading_day.unwrap_or_default(),
                *limit,
            )
        });
        let start = self.0.session.trade_events.len();
        let installed = self
            .0
            .install_assets(basis, session, confirmed, market)
            .map_err(error)?;
        if installed {
            self.capture_assets(py);
            for row in &self.0.session.trade_events[start..] {
                self.capture(py, None, |c| c.trade(row, None));
            }
        }
        Ok(installed)
    }
    #[getter]
    fn basis_current(&self) -> bool {
        self.0.basis_current()
    }
    #[getter]
    fn has_basis(&self) -> bool {
        self.0.has_basis()
    }
    fn estimate_last(
        &mut self,
        stock: bool,
        closed: bool,
        quotes: HashMap<String, assets::Quote>,
        window: assets::QuoteWindow,
    ) -> PyResult<Option<assets::Estimate<'_>>> {
        self.0
            .estimate_last(stock, closed, quotes, window)
            .map_err(error)
    }
    fn execution_position(
        &self,
        symbol: &str,
        execution: Option<&str>,
    ) -> PyResult<Option<PyQuantities>> {
        self.0
            .execution_position(symbol, execution)
            .map(|values| values.map(|row| PyQuantities { row }))
            .map_err(error)
    }
    fn read_assets(
        &self,
        py: Python<'_>,
        symbol: Option<&str>,
        execution: Option<&str>,
    ) -> PyResult<PyAssets> {
        PyAssets::view(py, self.0.read_assets(symbol, execution).map_err(error)?)
    }
    fn refresh_cash(
        &mut self,
        py: Python<'_>,
        revision: u64,
        cash: (f64, f64),
        update: assets::CashUpdate<String>,
    ) -> PyResult<Option<PyAssets>> {
        let (stamp, raw, day, fee, currency, balance) = update;
        let result = self
            .0
            .refresh_cash(
                revision,
                cash,
                (stamp, raw.as_str().into(), day, fee, currency, balance),
            )
            .map_err(error)?
            .map(|view| PyAssets::view(py, view))
            .transpose()?;
        if result.is_some() {
            self.capture(py, None, |c| c.cash(cash, revision));
        }
        Ok(result)
    }
    fn terminal_order(&self, key: Key) -> PyResult<Option<PyOrder>> {
        Ok(self
            .0
            .terminal_order(key)
            .map_err(error)?
            .map(PyOrder::from))
    }
    fn pending(&self, symbol: Option<&str>) -> Vec<PyOrder> {
        views(self.0.pending(symbol))
    }
    #[getter]
    fn order_snapshot_version(&self) -> u64 {
        self.0.order_snapshot_version()
    }
    fn order_snapshot(&self) -> PyResult<OrderView<PyOrder, PyOrder>> {
        let (active, resolved, complete, issue, version, sampled) =
            self.0.order_snapshot().map_err(error)?;
        let active = active
            .into_iter()
            .map(|(row, execution)| {
                let mut order = PyOrder::from(row);
                order.execution_id = execution;
                order
            })
            .collect();
        Ok((active, views(resolved), complete, issue, version, sampled))
    }
    fn expire_orders(&mut self, py: Python<'_>) {
        self.0.expire_orders();
        self.capture_invalidated(py);
    }
    #[getter]
    fn invalidated_version(&self) -> u64 {
        self.0.invalidated_version()
    }
    #[allow(clippy::too_many_arguments)]
    fn reconcile_orders(
        &mut self,
        py: Python<'_>,
        rows: Vec<Py<PyOrder>>,
        watermark: u64,
        drop_missing: bool,
        symbol: Option<&str>,
        sampled: String,
    ) -> PyResult<(Vec<usize>, Effects)> {
        let before = self.0.change_cursor();
        let (accepted, missing) = self
            .0
            .reconcile_orders(
                rows.iter().map(|o| o.get().row.clone()).collect(),
                watermark,
                drop_missing,
                symbol,
                sampled,
            )
            .map_err(error)?;
        if self.2.is_some() {
            for &index in &accepted {
                self.capture_order(py, rows[index].get(), "report");
            }
            for key in missing {
                self.capture(py, None, |c| c.missing(&key));
            }
        }
        Ok((accepted, self.effects(py, before)))
    }
    fn confirm_order(
        &mut self,
        py: Python<'_>,
        key: Key,
        row: Option<&PyOrder>,
        watermark: u64,
        sampled: String,
        project: bool,
    ) -> PyResult<Confirmation> {
        let before = self.0.change_cursor();
        let (accepted, terminal, repair) = self
            .0
            .confirm_order(key, row.map(|o| o.row.clone()), watermark, sampled, project)
            .map_err(error)?;
        if let Some(row) = row.filter(|_| accepted) {
            self.capture_order(py, row, "report");
        }
        Ok((
            accepted,
            terminal.map(PyOrder::from),
            repair,
            self.effects(py, before),
        ))
    }
    #[pyo3(signature = (row, closing, queried, sampled, watermark=None))]
    fn report(
        &mut self,
        py: Python<'_>,
        row: &PyOrder,
        closing: Option<bool>,
        queried: bool,
        sampled: String,
        watermark: Option<u64>,
    ) -> PyResult<(bool, Effects)> {
        let before = self.0.change_cursor();
        let accepted = self
            .0
            .accept_report(row.row.clone(), closing, queried, false, watermark, sampled)
            .map_err(error)?;
        if accepted {
            self.capture_order(py, row, "report");
        }
        Ok((accepted, self.effects(py, before)))
    }
    fn remember_metadata(&mut self, key: Key, data: PyOrderMetadata) -> PyResult<Option<PyOrder>> {
        let (execution_id, intent_id, parent_order_id, position_side, context) = data;
        self.0.remember_metadata(
            key.clone(),
            OrderMetadata {
                execution_id,
                intent_id,
                parent_order_id,
                position_side,
                context: Box::new(context),
            },
        );
        self.terminal_order(key)
    }
    fn metadata(
        &self,
        py: Python<'_>,
        id: String,
        symbol: Option<String>,
    ) -> Option<PyOrderMetadata> {
        self.0
            .metadata(id, symbol)
            .map(|row| order_metadata(py, row))
    }
    fn activity_symbols(&self) -> Vec<String> {
        self.0.activity_symbols()
    }
    fn observe_order(&mut self, row: &PyOrder) -> PyResult<()> {
        self.0.observe_order(row.row.clone()).map_err(error)
    }
    fn observe_trade(&mut self, row: &PyTrade, historical: bool) -> PyResult<()> {
        self.0
            .observe_trade(row.row.clone(), historical)
            .map_err(error)
    }
    fn order_trades(&self, key: Key) -> Vec<PyTrade> {
        views(self.0.order_trades(key))
    }
    fn record_failure(&mut self, failure: Failure) {
        self.0.record_failure(failure)
    }
    fn mark_query(&mut self, symbol: String, query: Query) {
        self.0.mark_query(symbol, query)
    }
    fn activity_snapshot(&self, symbol: Option<&str>) -> PyResult<ActivityView<PyOrder, PyTrade>> {
        let (orders, trades, failures, started, capacity, dropped, query) =
            self.0.activity_snapshot(symbol).map_err(error)?;
        Ok((
            views(orders),
            views(trades),
            failures,
            started,
            capacity,
            dropped,
            query,
        ))
    }
    #[setter]
    fn set_cash(&mut self, cash: (f64, f64)) -> PyResult<()> {
        self.0.set_cash(cash).map_err(error)
    }
    #[getter]
    fn cash(&self) -> Option<(f64, f64)> {
        self.0.cash()
    }
    #[getter]
    fn revision(&self) -> u64 {
        self.0.revision()
    }
    fn invalidate(&mut self) {
        self.0.invalidate()
    }
    #[getter]
    fn valid(&self) -> bool {
        self.0.valid()
    }
    #[getter]
    fn settled(&self) -> bool {
        self.0.settled()
    }
    #[getter]
    fn reconciling(&self) -> bool {
        self.0.reconciling()
    }
    fn submit(&mut self, key: Key, volume: f64) -> bool {
        self.0.submit(key, volume)
    }
    fn not_sent(&mut self, key: Key) {
        self.0.not_sent(key)
    }
    #[pyo3(signature=(row, terms, report=None))]
    fn record_trade(
        slf: &Bound<'_, Self>,
        row: &PyTrade,
        terms: FillTerms,
        report: Option<(Py<PyOrder>, String)>,
    ) -> PyResult<(bool, Effects)> {
        // 参数转换可能执行 Python 代码，转换完成后再独占账本。
        let py = slf.py();
        let mut book = slf.try_borrow_mut()?;
        let paired = report.as_ref().map(|(o, _)| o.get());
        let version = book.0.order_version();
        let before = book.0.change_cursor();
        let terms = match terms {
            FillTerms::Wallet(asset) => TradeTerms::Wallet(asset),
            FillTerms::Instrument((unit, cash_stock, require_close_split)) => {
                TradeTerms::Instrument {
                    unit,
                    cash_stock,
                    require_close_split,
                }
            }
        };
        let report = report
            .as_ref()
            .map(|(o, sampled)| (o.get().row.clone(), sampled.clone()));
        let delivered = book
            .0
            .record_trade(row.row.clone(), terms, report)
            .map_err(error)?;
        if book.2.is_some() {
            let changed = paired
                .filter(|_| book.0.order_version() != version)
                .and_then(|order| book.current_order(order));
            if delivered && !row.row.1 .0.is_empty() {
                book.capture(py, changed.as_ref(), |c| c.trade(&row.row, paired));
            } else if let Some(order) = changed {
                book.capture(py, None, |c| c.order(&order, "report"));
            }
        }
        Ok((delivered, book.effects(py, before)))
    }
    #[getter]
    fn symbols(&self) -> Vec<&str> {
        self.0.symbols()
    }
    #[pyo3(signature = (symbol=None))]
    fn readable(&self, symbol: Option<&str>) -> bool {
        self.0.readable(symbol)
    }
    fn position_quantities(&self, symbol: &str) -> PyResult<PyQuantities> {
        self.0
            .position_quantities(symbol)
            .map(|row| PyQuantities { row })
            .map_err(error)
    }
    #[pyo3(signature = (symbol=None))]
    fn positions(&self, symbol: Option<&str>) -> Option<Vec<PyPosition>> {
        self.0
            .positions(symbol)
            .map(|rows| rows.into_iter().map(PyPosition::live).collect())
    }
    fn held_symbols(&self) -> PyResult<HashSet<String>> {
        self.0.held_symbols().map_err(error)
    }
    fn net(&self, symbol: &str) -> PyResult<f64> {
        self.0.net(symbol).map_err(error)
    }
    fn single_close_offset(
        &self,
        symbol: &str,
        sell: bool,
        volume: f64,
        policy: (String, HashMap<String, String>, String),
    ) -> PyResult<&'static str> {
        let (exchange, overrides, fallback) = policy;
        let rules = crate::futures_close::policy(symbol, &exchange, &overrides, fallback);
        axile_accounting::futures::single_offset(&self.0, symbol, sell, volume, &rules)
            .map_err(PyValueError::new_err)
    }
    fn needs_recovery(&self) -> bool {
        self.0.needs_recovery()
    }
    fn stage_closed(
        slf: &Bound<'_, Self>,
        orders: bool,
        positions: bool,
        request: &Bound<'_, PyDict>,
        notification: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Py<PyAny>> {
        let closed = slf
            .borrow()
            .0
            .closed_session(orders, positions)
            .map_err(error)?;
        super::output::stage_closed(slf.py(), closed, request, notification)
    }
    // A portfolio preview is one read of the resident ledger. It cannot start or alter a plan.
    fn preview_weights<'py>(
        slf: &Bound<'py, Self>,
        inputs: Vec<(String, f64, Specification)>,
    ) -> PyResult<Bound<'py, PyDict>> {
        let rows = {
            let ledger = slf.borrow();
            let planning = ledger.0.planning(inputs.iter().map(|row| row.0.as_str()));
            inputs
                .iter()
                .map(|(symbol, weight, spec)| {
                    planning
                        .preview(symbol, *weight, spec)
                        .map(|size| (symbol, size))
                        .map_err(error)
                })
                .collect::<PyResult<Vec<_>>>()?
        };
        let out = PyDict::new(slf.py());
        for (symbol, size) in rows {
            out.set_item(
                symbol,
                super::engine::sizing_model(slf.py(), symbol, &size)?,
            )?;
        }
        Ok(out)
    }
    fn begin_cancel(&mut self) -> PyResult<PySweep> {
        self.0.begin_sweep().map(PySweep).map_err(error)
    }
    fn sending(&mut self, symbol: &str, token: u64) -> PyResult<()> {
        self.0.sending(symbol, token).map_err(command_error)
    }
    // 客户端委托号是主键，柜台号可先于客户端号到达。仅在别名改变时构造新快照。
    #[pyo3(signature = (fact, sampled=None))]
    fn stock_report(
        &mut self,
        py: Python<'_>,
        fact: ClientReport,
        sampled: Option<String>,
    ) -> PyResult<(Option<ClientReport>, Effects)> {
        let before = self.0.change_cursor();
        let fact = self.identify_stock(py, fact)?;
        let mut deliver = true;
        match &fact {
            ClientReport::Order(order) => {
                if let Some(time) = sampled {
                    if self
                        .0
                        .accept_report(order.get().row.clone(), None, false, false, None, time)
                        .map_err(error)?
                    {
                        self.capture_order(py, order.get(), "report");
                    }
                }
            }
            ClientReport::Trade(trade) => {
                if sampled.is_some() {
                    deliver = self
                        .0
                        .record_trade(
                            trade.get().row.clone(),
                            TradeTerms::Instrument {
                                unit: Some(1.),
                                cash_stock: true,
                                require_close_split: false,
                            },
                            None,
                        )
                        .map_err(error)?;
                    if deliver {
                        self.capture(py, None, |c| c.trade(&trade.get().row, None));
                    }
                }
            }
        }
        Ok((deliver.then_some(fact), self.effects(py, before)))
    }

    #[pyo3(signature = (rows, key=None))]
    fn stock_reports(
        &mut self,
        py: Python<'_>,
        rows: Vec<ClientReport>,
        key: Option<Key>,
    ) -> PyResult<(Vec<ClientReport>, Effects)> {
        let before = self.0.change_cursor();
        let mut facts = rows
            .into_iter()
            .map(|row| self.identify_stock(py, row))
            .collect::<PyResult<Vec<_>>>()?;
        if let Some((symbol, id)) = key {
            let canonical = self
                .0
                .client_order_id(symbol.clone(), String::new(), id)
                .map_err(error)?;
            facts.retain(|fact| matches!(fact, ClientReport::Trade(t) if t.get().row.0.0 == symbol && t.get().row.1.0 == canonical));
        }
        Ok((facts, self.effects(py, before)))
    }
    fn sell_requires_query(&self) -> bool {
        self.0.sell_requires_query()
    }
    fn check_sell(&self, symbol: &str, qty: f64, broker: Option<f64>) -> PyResult<()> {
        self.0.check_sell(symbol, qty, broker).map_err(error)
    }
    fn fail_send(&mut self, symbol: &str, token: u64, rejected: bool) -> PyResult<bool> {
        self.0.fail_send(symbol, token, rejected).map_err(error)
    }
    fn submitted(
        &mut self,
        py: Python<'_>,
        symbol: &str,
        token: Option<u64>,
        row: &PyOrder,
        sampled: String,
    ) -> PyResult<Effects> {
        let before = self.0.change_cursor();
        self.0
            .submitted(symbol, token, row.row.clone(), sampled)
            .map_err(command_error)?;
        self.capture_order(py, row, "submitted");
        Ok(self.effects(py, before))
    }
    fn ctp_order_fields(&self, key: Key) -> Option<(axile_accounting::activity::CtpKey, String)> {
        self.0.ctp_order_fields(&key)
    }
    fn stock_tick(&mut self, symbol: String, price: f64, timestamp: f64, stamp: String) {
        self.0.stock_tick(symbol, price, timestamp, stamp)
    }
    fn clear_stock_ticks(&mut self) {
        self.0.channels.stock_ticks.clear()
    }
    fn index_order_identities(
        &mut self,
        py: Python<'_>,
        rows: Vec<Py<PyOrder>>,
    ) -> PyResult<Effects> {
        let before = self.0.change_cursor();
        for order in rows {
            let row = &order.get().row;
            self.0
                .session
                .associate_order(&row.0, &row.2)
                .map_err(error)?;
        }
        self.0.settle_trades().map_err(error)?;
        Ok(self.effects(py, before))
    }
    fn missing_order_identities(&self, trades: Vec<Py<PyTrade>>) -> bool {
        trades
            .iter()
            .any(|trade| self.0.trade_order(&trade.get().row).is_none())
    }
    fn identify_trade(&self, trade: &PyTrade) -> PyResult<PyTrade> {
        let mut row = trade.row.clone();
        row.0 .3 = row.0 .3.trim().to_owned();
        row.1 .0 = self
            .0
            .trade_order(&row)
            .ok_or_else(|| error(runtime("成交缺少唯一可验证的订单关联")))?;
        Ok(row.into())
    }
    fn orders_blocked(&self) -> bool {
        self.0.blocked()
    }
    fn ctp_restore(&mut self, facts: HashMap<String, Py<PyAny>>) {
        self.0.channels.restore(
            facts
                .into_iter()
                .map(|(id, fact)| (id, Box::new(fact) as axile_accounting::channels::Payload)),
        )
    }
    fn ctp_submission(&self, py: Python<'_>, id: &str) -> Option<Py<PyAny>> {
        self.0
            .channels
            .submission(id)
            .map(|v| v.downcast_ref::<Py<PyAny>>().unwrap().clone_ref(py))
    }
    fn ctp_reported(&mut self, id: &str, fact: Option<Py<PyAny>>) {
        self.0.channels.reported(
            id,
            fact.map(|f| Box::new(f) as axile_accounting::channels::Payload),
        )
    }
    fn take_trade_events(&mut self) -> Vec<PyTrade> {
        self.0
            .session
            .trade_events
            .drain(..)
            .map(PyTrade::from)
            .collect()
    }
    #[allow(clippy::too_many_arguments)]
    fn estimate_ctp(
        &mut self,
        revision: u64,
        day: String,
        limit: f64,
        inputs: HashMap<String, valuation::CtpInput>,
    ) -> PyResult<Option<valuation::CtpView<'_>>> {
        self.0
            .estimate_ctp(revision, day, limit, inputs)
            .map_err(error)
    }
    fn wallet_mark(&mut self, symbol: String, price: f64, time: i64, now: i64, age: u64) {
        self.0.wallet_mark(symbol, price, time, now, age)
    }
    fn clear_marks(&mut self, symbol: Option<&str>) {
        self.0.clear_marks(symbol)
    }
    fn estimate_wallet(
        &mut self,
        now: i64,
        age: u64,
    ) -> PyResult<Option<valuation::WalletView<'_>>> {
        self.0.estimate_wallet(now, age).map_err(error)
    }
    fn wallet_snapshot(
        &mut self,
        py: Python<'_>,
        wallet: WalletSnapshot,
        funds: WalletFunds<String>,
        details: Vec<WalletDetail<String>>,
        revision: u64,
        scope: (Option<String>, bool),
    ) -> PyResult<Option<PyAssets>> {
        let (equity, available, observed, raw, generation) = funds;
        let funds = (equity, available, observed, raw.as_str().into(), generation);
        let details = details
            .into_iter()
            .map(|(row, pnl, stamp, notional, raw)| {
                (row, pnl, stamp, notional, raw.as_str().into())
            })
            .collect();
        let result = self
            .0
            .wallet_snapshot(wallet, funds, details, revision, scope)
            .map_err(error)?
            .map(|view| PyAssets::view(py, view))
            .transpose()?;
        if result.is_some() {
            self.capture_assets(py);
        }
        Ok(result)
    }
    fn wallet_update(
        &mut self,
        py: Python<'_>,
        updates: Vec<BalanceUpdate>,
        positions: Vec<WalletRow>,
        time: i64,
        order: bool,
    ) -> PyResult<bool> {
        let event = self
            .2
            .as_ref()
            .map(|_| (updates.clone(), positions.clone()));
        let accepted = self
            .0
            .wallet_update(updates, positions, time, order)
            .map_err(error)?;
        if let Some((updates, positions)) = event.filter(|_| accepted) {
            self.capture(py, None, |c| c.wallet(positions.iter(), &updates));
        }
        Ok(accepted)
    }
    fn register_terminal(&mut self, py: Python<'_>, key: Key, output: Py<PyAny>) -> Effects {
        let before = self.0.change_cursor();
        self.0.register_terminal(key, std::sync::Arc::new(output));
        self.effects(py, before)
    }
    fn finish_delivery(&mut self, order: &PyOrder, origin: &Bound<'_, PyAny>, written: bool) {
        self.0.delivery.finish(&order.row, written, |output| {
            origin.is(terminal_context(output))
        });
    }
}

#[pyclass(name = "OrderSweep", module = "axile.server._native._trading")]
struct PySweep(engine::Sweep);

#[pymethods]
impl PySweep {
    fn advance(&mut self, book: &PyLedger, issue: Option<ErrorRow>) -> Option<PyCommand> {
        self.0.respond(issue.map(failure));
        self.0.next(&book.0, false).map(|action| {
            PyCommand(engine::Command {
                ticket: 0,
                symbol: String::new(),
                leg: 0,
                action,
            })
        })
    }

    fn finish(&self, book: &mut PyLedger) -> (HashMap<Key, f64>, Option<(bool, String)>) {
        let pending = self.0.pending(&book.0);
        (book.0.cancel_deltas(), pending)
    }
}

use axile_accounting::channels::Turnover;
type PyCtpSnapshot<'a> = (Option<PyRef<'a, PyTurnover>>, f64);
#[pyclass(name = "Turnover", module = "axile.server._native._trading")]
pub(super) struct PyTurnover(Turnover);
#[pymethods]
impl PyTurnover {
    #[staticmethod]
    fn aggregate(assets: &PyAssets) -> Option<Self> {
        Turnover::new(assets.turnover()).map(Self)
    }
}
