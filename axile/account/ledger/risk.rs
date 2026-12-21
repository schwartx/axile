//! 账户流控会话、等待队列与审计。等待期间不持有原生对象借用。
use super::ledger::error;
use axile_accounting::control::{AuditRow, ControlSession, Hit, Policy, Progress, Quota, Ticket};
use pyo3::{
    exceptions::{PyRuntimeError, PyValueError},
    prelude::*,
    types::PyDict,
};
use std::collections::HashMap;
// 公共端点按网络出口共享限流，签名请求使用各自的账户额度。
#[pyclass(name = "PublicRequests", module = "axile.shared._native._trading")]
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
#[path = "control_records.rs"]
mod control_records;
#[path = "projection.rs"]
mod projection;
use axile_storage::QuotaMessage;
use projection::*;
use serde_json::{json, Value};

#[derive(Default)]
struct RequestFields {
    seq: u64,
    incomplete: bool,
    fields: HashMap<usize, Value>,
}

#[derive(Default)]
#[pyclass(subclass, name = "Risk", module = "axile.shared._native._trading")]
pub(crate) struct PyRisk(
    pub(super) axile_accounting::control::Risk,
    HashMap<String, RequestFields>,
    HashMap<u64, std::sync::Arc<tokio::sync::Notify>>,
    Option<Py<PyAny>>,
    HashMap<u64, Py<PyAny>>,
);

#[pymethods]
impl PyRisk {
    #[new]
    fn new() -> Self {
        Self::default()
    }
    #[getter]
    fn on_change(&self, py: Python<'_>) -> Option<Py<PyAny>> {
        self.3.as_ref().map(|cb| cb.clone_ref(py))
    }
    #[setter]
    fn set_on_change(&mut self, callback: Option<Py<PyAny>>) {
        self.3 = callback;
    }
    pub(crate) fn wake(&self, py: Python<'_>) -> PyResult<()> {
        for event in self.2.values() {
            event.notify_one();
        }
        for event in self.4.values() {
            event.call_method0(py, "set")?;
        }
        Ok(())
    }
    fn notify_external(&self, py: Python<'_>, ticket: u64) -> PyResult<bool> {
        if let Some(event) = self.4.get(&ticket) {
            event.call_method0(py, "set")?;
            return Ok(true);
        }
        Ok(if let Some(event) = self.2.get(&ticket) {
            event.notify_one();
            true
        } else {
            false
        })
    }
    fn signal(&self, py: Python<'_>, ticket: Option<u64>) -> PyResult<()> {
        if let Some(t) = ticket {
            if self.notify_external(py, t)? {
                return Ok(());
            }
            if let Some(callback) = &self.3 {
                callback.call0(py)?;
            }
        }
        Ok(())
    }
    pub(crate) fn interrupt(&mut self) {
        self.0.interrupt();
    }
    #[pyo3(signature=(id, identity, source, policy, ms, path=None, active=None))]
    pub(crate) fn open_control(
        slf: &Bound<'_, Self>,
        id: String,
        identity: (Option<u128>, String),
        source: String,
        policy: Policy,
        ms: i64,
        path: Option<String>,
        active: Option<String>,
    ) -> PyResult<()> {
        let session = ControlSession::from_policy(policy, source).map_err(error)?;
        let w = session.window(ms).map_err(error)?;
        let zone = session.timezone.name();
        let cached = slf
            .try_borrow()?
            .0
            .quota
            .baseline
            .as_ref()
            .filter(|(date, tz, _)| *date == w.0 && tz == zone)
            .map(|(_, _, incomplete)| *incomplete);
        let baseline = if let (Some(path), None) = (path, cached) {
            let (day, start, end) =
                axile_storage::effective_window(ms, zone).map_err(PyValueError::new_err)?;
            let request = json!({"account_id":identity.0,"control_date":day,"start_ms":start,"end_ms":end,"active_instance_id":active});
            Some(
                slf.py()
                    .detach(|| axile_storage::load_baseline(&path, &request))
                    .map_err(|e| PyRuntimeError::new_err(e.to_string()))?,
            )
        } else {
            None
        };
        let mut risk = slf.try_borrow_mut()?;
        if let (Some(account), broker_type) = identity {
            risk.0
                .quota
                .bind((account.to_string(), broker_type))
                .map_err(error)?;
        }
        risk.0.quota.prune(&w);
        let incomplete = baseline
            .as_ref()
            .map(|b| b.incomplete)
            .or(cached)
            .unwrap_or(false);
        if let Some(baseline) = baseline {
            if !baseline.valid_buckets() {
                return Err(PyValueError::new_err("无效额度时间桶"));
            }
            if baseline.control_date != w.0 {
                return Err(PyValueError::new_err("额度基线已跨日，请重新准备"));
            }
            risk.0.quota.baseline = Some((w.0.clone(), zone.into(), incomplete));
            baseline.restore(&mut risk.0.quota, &w);
        }
        risk.1.insert(
            id.clone(),
            RequestFields {
                incomplete,
                ..Default::default()
            },
        );
        risk.0.controls.insert(id, session);
        Ok(())
    }
    pub(crate) fn open_message(&self, io: &Bound<'_, PyAny>) -> PyResult<Vec<u8>> {
        let id = io.getattr("instance_id")?.extract::<String>()?;
        let session = self.0.control(&id).map_err(error)?;
        let mut metadata = session_metadata(io, session)?;
        metadata["status"] = json!("active");
        metadata["finished_at_ms"] = Value::Null;
        encode_message(QuotaMessage::Open(metadata))
    }
    pub(crate) fn close_control(&mut self, id: &str) {
        self.1.remove(id);
        self.0.controls.remove(id);
    }
    #[pyo3(signature=(io,ms,display=true,committed=None))]
    pub(crate) fn control_snapshot<'py>(
        &mut self,
        io: &Bound<'py, PyAny>,
        ms: i64,
        display: bool,
        committed: Option<bool>,
    ) -> PyResult<Bound<'py, pyo3::types::PyBytes>> {
        let mut frame = self.snapshot_for(io, ms, display)?;
        if display {
            frame["actual_policy"] = axile_storage::control_input(&io.getattr("policy")?)?;
        }
        if let Some(done) = committed {
            frame["status"] = json!(if done { "idle" } else { "incomplete" });
            frame["committed"] = json!(done);
        }
        let bytes =
            serde_json::to_vec(&frame).map_err(|e| PyRuntimeError::new_err(e.to_string()))?;
        Ok(pyo3::types::PyBytes::new(io.py(), &bytes))
    }
    pub(crate) fn flush_control(
        slf: PyRef<'_, Self>,
        io: &Bound<'_, PyAny>,
        now: i64,
        created: &str,
        close: bool,
    ) -> PyResult<(Option<Vec<u8>>, Option<String>)> {
        let id = io.getattr("instance_id")?.extract::<String>()?;
        let session = slf.0.control(&id).map_err(error)?;
        let mut events = Vec::new();
        for (&i, row) in &session.events {
            if ControlSession::diagnostic(row) {
                events.push(slf.event(io, &id, session, i, row)?);
            }
        }
        if !close && events.is_empty() {
            return Ok((None, None));
        }
        let mut request = json!({"events":events,"warning_created_at":created,"counter_deltas":[]});
        let mut receipt = None;
        if close {
            let deltas = Self::deltas_for(session, io, &id, None)?;
            let counts = deltas
                .iter()
                .map(|row| {
                    (
                        row["delta_uid"].as_str().unwrap().to_owned(),
                        row["delta_count"].as_i64().unwrap(),
                    )
                })
                .collect();
            request["counter_deltas"] = Value::Array(deltas);
            let mut metadata = session_metadata(io, session)?;
            metadata["finished_at_ms"] = json!(now);
            request["close_session"] = metadata;
            receipt = Some(QuotaMessage::Commit {
                session: id,
                counts,
            });
        }
        let path = io.getattr("storage_path")?.extract::<String>()?;
        drop(slf);
        let result = io
            .py()
            .detach(|| axile_storage::flush_records(&path, &request))
            .map_err(|e| PyRuntimeError::new_err(e.to_string()))?;
        if let Some(error) = result["warning_error"].as_str() {
            return Ok((None, Some(error.to_owned())));
        }
        Ok((receipt.map(encode_message).transpose()?, None))
    }
    pub(super) fn wait_control(
        slf: &Bound<'_, Self>,
        io: &Bound<'_, PyAny>,
        op: &str,
        symbol: Option<&str>,
        order: Option<&str>,
        validate: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<usize> {
        if !axile_accounting::control::operations().any(|key| key == op) {
            return Err(PyValueError::new_err(format!("未知账户指令: {op}")));
        }
        let id = io.getattr("instance_id")?.extract::<String>()?;
        let source = io.getattr("operation_source")?.extract::<String>()?;
        let clock = io.getattr("wait_clock")?;
        let checkpoint = io.getattr("termination_checkpoint")?;
        let (deadline, cleanup, reserved): (Option<f64>, bool, Option<Ticket>) = match validate {
            Some(check) => check.call0()?.extract()?,
            None => (None, false, None),
        };
        let mut ms = io.call_method0("_now_ms")?.extract::<i64>()?;
        let key = slf
            .try_borrow_mut()?
            .0
            .enqueue_operation(&id, reserved, op, symbol, ms, deadline)
            .map_err(error)?;
        let native = crate::runtime::clock::installed();
        let mut waiter: Option<std::sync::Arc<tokio::sync::Notify>> = None;
        let mut event: Option<Bound<'_, PyAny>> = None;
        // 每次只借用风控推进一步。回调、等待和唤醒期间允许其他线程释放额度。
        let result = (|| loop {
            if let Some(e) = &event {
                e.call_method0("clear")?;
            }
            if !cleanup && !checkpoint.is_none() {
                checkpoint.call1((symbol,))?;
            }
            ms = io.call_method0("_now_ms")?.extract()?;
            let now = clock.call_method0("monotonic")?.extract::<f64>()?;
            if let (Some(_), Some(check)) = (reserved, validate) {
                check.call0()?;
            }
            let progress = slf
                .try_borrow_mut()?
                .0
                .progress_operation(&id, key, &source, order, ms, now)
                .map_err(error)?;
            let delay = match progress {
                Progress::Timeout => {
                    return Err(pyo3::exceptions::PyTimeoutError::new_err(
                        "等待账户流控额度超时",
                    ))
                }
                Progress::Complete(index) => return Ok(index),
                Progress::Wait(delay) => delay,
            };
            if let Some(clock) = &native {
                let Some(event) = waiter.as_ref() else {
                    let event = std::sync::Arc::new(tokio::sync::Notify::new());
                    slf.try_borrow_mut()?.2.insert(key.1, event.clone());
                    waiter = Some(event);
                    continue;
                };
                let next = slf.try_borrow()?.0.quota.next(ms);
                slf.try_borrow()?.signal(slf.py(), next)?;
                slf.py().detach(||pyo3_async_runtimes::tokio::get_runtime().block_on(async {
                    if let Some(seconds)=delay {
                        tokio::select!{_=event.notified()=>(),_=clock.wait_deadline(now+seconds)=>()}
                    }else{event.notified().await;}
                }));
                continue;
            }
            let Some(e) = &event else {
                // 注册后重查，避免漏掉注册期间的额度释放或中断。
                let signal = slf.py().import("threading")?.call_method0("Event")?;
                slf.try_borrow_mut()?
                    .4
                    .insert(key.1, signal.clone().unbind());
                event = Some(signal);
                continue;
            };
            let next = slf.try_borrow()?.0.quota.next(ms);
            slf.call_method1("signal", (next,))?;
            if let Some(seconds) = delay {
                if !clock
                    .call_method1("event_wait", (e, seconds))?
                    .is_truthy()?
                    && clock.call_method0("monotonic")?.extract::<f64>()? <= now
                    && io.call_method0("_now_ms")?.extract::<i64>()? <= ms
                {
                    return Err(pyo3::exceptions::PyTimeoutError::new_err(
                        "流控等待已达到时钟边界",
                    ));
                }
            } else {
                e.call_method0("wait")?;
            }
        })();
        let next = slf.try_borrow_mut()?.0.quota.release(key, ms);
        if waiter.is_some() {
            slf.try_borrow_mut()?.2.remove(&key.1);
        }
        if event.is_some() {
            slf.try_borrow_mut()?.4.remove(&key.1);
        }
        slf.call_method1("signal", (next,))?;
        result
    }
    pub(super) fn control_fields<'py>(
        &mut self,
        io: &Bound<'py, PyAny>,
        index: usize,
        fields: &Bound<'py, PyDict>,
    ) -> PyResult<Option<String>> {
        let id = io.getattr("instance_id")?.extract::<String>()?;
        self.remember_fields(&id, index, fields)?;
        let session = self.0.control(&id).map_err(error)?;
        let (request, ms, _, blocked, _) = &session.events[&index].0;
        blocked
            .as_ref()
            .map(|hit| {
                detail(io, session, &request.2, request.3.as_deref(), *ms, hit)
                    .map(|v| v["message"].as_str().unwrap().to_owned())
            })
            .transpose()
    }
    pub(super) fn control_mirror(&self, io: &Bound<'_, PyAny>, index: usize) -> PyResult<Vec<u8>> {
        let id = io.getattr("instance_id")?.extract::<String>()?;
        let session = self.0.control(&id).map_err(error)?;
        let row = &session.events[&index];
        let warning = if row.0 .4.is_some() {
            Some(self.event(io, &id, session, index, row)?)
        } else {
            None
        };
        let deltas = Self::deltas_for(session, io, &id, Some(index))?;
        encode_message(QuotaMessage::Update {
            session: id,
            deltas,
            warning,
        })
    }
    pub(super) fn confirm(&mut self, id: &str, index: usize, ms: i64, now: f64) -> PyResult<()> {
        let b = &mut self.0;
        let session = b
            .controls
            .get_mut(id)
            .ok_or_else(|| PyRuntimeError::new_err("流控会话已结束"))?;
        b.quota.confirm(session, index, ms, now).map_err(error)
    }
    #[pyo3(signature=(id, index, outcome, order=None, limit=None))]
    pub(super) fn finish(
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
        session.outcome(index, outcome, order).map_err(error)
    }
}

fn session_metadata(io: &Bound<'_, PyAny>, session: &ControlSession) -> PyResult<Value> {
    let mut metadata = json!({"timezone":session.timezone.name()});
    for key in [
        "instance_id",
        "account_id",
        "execution_id",
        "context_kind",
        "source",
        "started_at_ms",
    ] {
        metadata[key] = axile_storage::control_input(&io.getattr(key)?)?;
    }
    Ok(metadata)
}

fn encode_message(message: QuotaMessage) -> PyResult<Vec<u8>> {
    serde_json::to_vec(&message).map_err(|e| PyRuntimeError::new_err(e.to_string()))
}
