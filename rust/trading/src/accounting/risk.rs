//! 账户流控会话、等待队列与审计。等待期间不持有原生对象借用。
use super::ledger::error;
use axile_accounting::control::{
    AuditRow, Bucket, ControlSession, Hit, Progress, QueueRow, Quota, Window,
};
use pyo3::{
    exceptions::{PyRuntimeError, PyValueError},
    prelude::*,
    types::PyDict,
};
use std::collections::HashMap;
// 公共端点按网络出口共享限流，签名请求使用各自的账户额度。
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

#[pyclass(name = "Risk", module = "axile.server._native._trading")]
pub(super) struct PyRisk(
    pub(super) axile_accounting::control::Risk,
    HashMap<String, RequestFields>,
    #[pyo3(get, name = "signals")] Py<PyDict>,
    #[pyo3(get, set, name = "on_change")] Option<Py<PyAny>>,
);

impl PyRisk {
    // Python 提供时钟和 I/O 唤醒对象；等待、回调时没有额度借用。
    fn authorize(
        slf: &Bound<'_, Self>,
        io: &Bound<'_, PyAny>,
        id: &str,
        request: (Option<u64>, String, Option<String>, Option<String>),
        source: &str,
        deadlines: Vec<f64>,
        budget: Option<&Bound<'_, PyAny>>,
        checkpoint: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<(usize, Option<Hit>)> {
        let (command, op, symbol, order) = request;
        let validate =
            || -> PyResult<(Option<f64>, bool, Option<axile_accounting::control::Ticket>)> {
                if let Some(validate) = budget {
                    return validate
                        .call1((
                            id,
                            &op,
                            symbol.as_deref(),
                            &deadlines,
                            command,
                            order.as_deref(),
                        ))?
                        .extract();
                }
                if command.is_some() {
                    return Err(PyRuntimeError::new_err("缺少预留额度凭据"));
                }
                Ok((deadlines.iter().copied().reduce(f64::min), false, None))
            };
        let (deadline, cleanup, ticket) = validate()?;
        let clock = io.getattr("wait_clock")?;
        let wall = || io.call_method0("_now_ms")?.extract::<i64>();
        let now = || clock.call_method0("monotonic")?.extract::<f64>();
        let start = wall()?;
        let key = slf
            .try_borrow_mut()?
            .0
            .enqueue_operation(id, ticket, &op, symbol.as_deref(), start, deadline)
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
                if ticket.is_some() {
                    validate()?;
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
}
#[pymethods]
impl PyRisk {
    #[new]
    fn new(py: Python<'_>) -> Self {
        Self(
            Default::default(),
            Default::default(),
            PyDict::new(py).unbind(),
            None,
        )
    }
    fn interrupt(&mut self) {
        self.0.interrupt();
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
        let mut risk = slf.try_borrow_mut()?;
        if let (Some(account), channel) = identity {
            risk.0.quota.bind((account, channel)).map_err(error)?;
        }
        risk.0.quota.prune(&w);
        if let Some(baseline) = baseline {
            if baseline.control_date != w.0 {
                return Err(PyValueError::new_err("额度基线已跨日，请重新准备"));
            }
            risk.0.quota.baseline = Some((
                w.0.clone(),
                session.timezone.name().into(),
                baseline.incomplete,
            ));
            baseline.restore(&mut risk.0.quota, &w);
        }
        risk.1.insert(id.clone(), RequestFields::default());
        risk.0.controls.insert(id, session);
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
    fn control_outcome(&mut self, id: &str, index: usize, outcome: String) -> PyResult<()> {
        self.0
            .controls
            .get_mut(id)
            .ok_or_else(|| PyRuntimeError::new_err("流控会话已结束"))?
            .outcome(index, outcome);
        Ok(())
    }
    // 只在队列取得许可后调用 SDK；阻塞、重入回调和结果投递期间不借用风控。
    #[pyo3(signature=(io, request, source, deadlines, budget, call, metadata))]
    fn dispatch(
        slf: &Bound<'_, Self>,
        io: &Bound<'_, PyAny>,
        request: (Option<u64>, String, Option<String>, Option<String>),
        source: &str,
        deadlines: Vec<f64>,
        budget: Option<&Bound<'_, PyAny>>,
        call: &Bound<'_, PyAny>,
        metadata: &Bound<'_, PyDict>,
    ) -> PyResult<Py<PyAny>> {
        let id = io.getattr("instance_id")?.extract::<String>()?;
        let native_request = metadata.contains("request_name")?;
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
            budget,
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
                // 先取出本次实际变动的累计桶，再释放风控借用。同步等待期间允许回报重入。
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
        if let Err(err) = &result {
            // 在借用风控前读取异常，避免 Python 异常归一化期间重入。
            let exception = err.value(io.py());
            if let Ok(limit) = exception.getattr("rate_limit_observation") {
                let (kind, now, deadline): (String, i64, Option<i64>) = limit.extract()?;
                slf.try_borrow_mut()?
                    .0
                    .quota
                    .feedback(&kind, now, deadline)
                    .map_err(error)?;
            }
            if (native_request || op == "place_order")
                && io.getattr("channel")?.extract::<String>()? == "ctp"
            {
                if let Ok(code) = exception
                    .getattr("return_code")
                    .and_then(|v| v.extract::<i32>())
                {
                    let now = io.call_method0("_now_ms")?.extract::<i64>()?;
                    let attempts = io
                        .call_method0("active_attempt_indices")?
                        .extract::<Vec<usize>>()?;
                    let fields = PyDict::new(io.py());
                    fields.set_item("return_code", code)?;
                    let mut book = slf.try_borrow_mut()?;
                    if code == -3 {
                        book.0
                            .quota
                            .feedback("ctp_second", now, None)
                            .map_err(error)?;
                    }
                    for attempt in attempts {
                        book.remember_fields(&id, attempt, &fields)?;
                        book.control_outcome(&id, attempt, "broker_sync_rejected".into())?;
                    }
                }
            }
        }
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
}
