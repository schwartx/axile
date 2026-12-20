//! 账户流控会话、等待队列与审计。等待期间不持有原生对象借用。
use super::ledger::error;
use axile_accounting::control::{
    AuditRow, Bucket, ControlSession, Hit, Progress, QueueRow, Quota, Ticket, Window,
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
    fn limited(&mut self, scope: &str, until: i64) -> i64 {
        self.0.feedback(scope, until)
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
    fn enqueue(
        &mut self,
        id: &str,
        reserved: Option<Ticket>,
        op: &str,
        symbol: Option<&str>,
        ms: i64,
        deadline: Option<f64>,
    ) -> PyResult<Ticket> {
        if !axile_accounting::control::operations().any(|key| key == op) {
            return Err(PyValueError::new_err(format!("未知账户指令: {op}")));
        }
        self.0
            .enqueue_operation(id, reserved, op, symbol, ms, deadline)
            .map_err(error)
    }
    fn poll(
        &mut self,
        id: &str,
        key: Ticket,
        source: &str,
        order: Option<&str>,
        ms: i64,
        now: f64,
    ) -> PyResult<(Option<usize>, Option<f64>, Option<u64>)> {
        match self
            .0
            .progress_operation(id, key, source, order, ms, now)
            .map_err(error)?
        {
            Progress::Timeout => Err(pyo3::exceptions::PyTimeoutError::new_err(
                "等待账户流控额度超时",
            )),
            Progress::Wait(delay) => Ok((None, delay, self.0.quota.next(ms))),
            Progress::Complete(index, _) => Ok((Some(index), None, None)),
        }
    }
    fn release(&mut self, key: Ticket, ms: i64) -> Option<u64> {
        self.0.quota.release(key, ms)
    }
    fn control_fields<'py>(
        &mut self,
        io: &Bound<'py, PyAny>,
        index: usize,
        fields: &Bound<'py, PyDict>,
    ) -> PyResult<Option<(Bound<'py, PyDict>, String)>> {
        let id = io.getattr("instance_id")?.extract::<String>()?;
        self.remember_fields(&id, index, fields)?;
        let session = self.0.control(&id).map_err(error)?;
        let receipt = &session.events[&index].0;
        receipt
            .3
            .as_ref()
            .map(|hit| self.blocked_for(io, &id, index, hit))
            .transpose()
    }
    fn control_mirror<'py>(
        &self,
        io: &Bound<'py, PyAny>,
        index: usize,
    ) -> PyResult<(Vec<Bound<'py, PyDict>>, Option<Bound<'py, PyDict>>)> {
        let id = io.getattr("instance_id")?.extract::<String>()?;
        let session = self.0.control(&id).map_err(error)?;
        let row = &session.events[&index];
        let warning = if row.0 .4.is_some() {
            Some(self.event(io, &id, session, index, row)?)
        } else {
            None
        };
        Ok((self.deltas_for(io, &id, Some(index))?, warning))
    }
    fn confirm(&mut self, id: &str, index: usize, ms: i64, now: f64) -> PyResult<()> {
        let b = &mut self.0;
        let session = b
            .controls
            .get_mut(id)
            .ok_or_else(|| PyRuntimeError::new_err("流控会话已结束"))?;
        b.quota.confirm(session, index, ms, now).map_err(error)
    }
    #[pyo3(signature=(id, index, outcome, order=None, limit=None))]
    fn finish(
        &mut self,
        id: &str,
        index: usize,
        outcome: String,
        order: Option<String>,
        limit: Option<(&str, i64)>,
    ) -> PyResult<()> {
        if let Some((scope, until)) = limit {
            self.0.quota.feedback(scope, until);
        }
        let session = self
            .0
            .controls
            .get_mut(id)
            .ok_or_else(|| PyRuntimeError::new_err("流控会话已结束"))?;
        if let Some(order) = order {
            session
                .events
                .get_mut(&index)
                .ok_or_else(|| PyRuntimeError::new_err("流控记录已过期"))?
                .3 = Some(order);
        }
        session.outcome(index, outcome);
        Ok(())
    }
}
