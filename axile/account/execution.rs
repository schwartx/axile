//! 手动、定时、补发共用一条路径。占位发生在第一次等待之前，回执提交后交易独立于 RPC。
mod algorithm;
mod commands;
mod context;
pub(crate) mod engine;
pub(super) mod executor;
pub(super) mod orders;
mod output;
mod feed;
pub(crate) mod request;
pub(crate) mod planning;
pub(crate) mod driver;
mod trade;
pub(super) use trade::normalize;
mod control;
pub(crate) use control::Control;
mod records;

use super::{
    codec::{self, payload},
    ledger::{self, assets, facts::{self, PyOrder, PyTrade}, Ledger},
    price,
    quota::{dispatch, risk},
};
use super::{db, id, pb, schedule::Market, Account, Error, Permit, Result, Topic};
use serde_json::{json, Value};
use std::sync::Arc;

pub(super) struct Execution {
    pub progress: pb::Progress,
    control: Arc<Control>,
}

pub(super) struct Command {
    request: pb::ExecuteRequest,
    kind: &'static str,
}

impl Command {
    pub fn new(request: pb::ExecuteRequest, web: bool) -> Result<Self> {
        let manual = request.trigger_source == "manual";
        let id = &request.command_id;
        if web
            && (!manual
                || request.supplement_step_id.is_some()
                || !request.session_json.is_empty()
                || id.len() != 32
                || !id
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
        {
            return Err(Error::invalid("浏览器仅允许手动执行"));
        }
        let kind = match request.kind() {
            pb::execute_request::Kind::Rebalance if !id.is_empty() => "rebalance",
            pb::execute_request::Kind::ClearPositions
                if !id.is_empty() && manual && request.supplement_step_id.is_none() =>
            {
                "clear_positions"
            }
            _ => return Err(Error::invalid("执行请求无效")),
        };
        Ok(Self { request, kind })
    }

    pub fn scheduled(command_id: String, supplement_step_id: Option<String>) -> Self {
        Self {
            kind: "rebalance",
            request: pb::ExecuteRequest {
                command_id,
                trigger_source: "scheduler".into(),
                supplement_step_id,
                kind: pb::execute_request::Kind::Rebalance as i32,
                ..Default::default()
            },
        }
    }
}

impl Account {
    pub(super) fn receipt(&self, key: &str) -> Result<Value> {
        let row = db::lookup(
            &self.path,
            &json!({"account_id":self.account_id, "execution_id":key}),
        )?;
        if !row.is_null() && row["account_id"] != self.account_id {
            return Err(Error::missing("执行不属于该账户"));
        }
        Ok(row)
    }

    pub(super) fn status(&self, query: pb::ExecutionQuery) -> Result<pb::ExecutionStatus> {
        let row = self.receipt(&query.execution_id)?;
        if row.is_null() {
            return Err(Error::missing("账户没有此执行"));
        }
        Ok(pb::ExecutionStatus {
            execution_id: row["execution_id"].as_str().unwrap().into(),
            status: row["status"].as_str().unwrap().into(),
            kind: row["kind"].as_str().unwrap().into(),
        })
    }

    pub(super) fn admission(&self) -> Result<(Permit, Permit)> {
        let slot = self.reserve()?;
        let admission = self
            .admission
            .clone()
            .try_lock_owned()
            .map_err(|_| Error::busy("正在终止账户执行"))?;
        Ok((slot, admission))
    }

    pub(super) fn accept(
        self: &Arc<Self>,
        command: Command,
        permits: Result<(Permit, Permit)>,
        scheduled: Option<Market>,
    ) -> Result<pb::ExecutionAccepted> {
        let request = command.request;
        let previous = self.receipt(&request.command_id)?;
        if !previous.is_null() {
            if previous["kind"] != command.kind {
                return Err(Error::invalid("执行身份冲突"));
            }
            return Ok(pb::ExecutionAccepted {
                execution_id: previous["execution_id"].as_str().unwrap().into(),
            });
        }
        let (slot, _admission) = permits?;
        self.current()?;
        let clear = command.kind == "clear_positions";
        let key = id();
        let market = match scheduled {
            Some(m) => m,
            None => self.market(self.clock.shanghai(), clear)?,
        };
        let timestamp = self.clock.now();
        let progress = pb::Progress {
            execution_id: Some(key.clone()),
            phase: "triggered".into(),
            changed_at: timestamp.clone(),
            status: "RUNNING".into(),
            kind: command.kind.into(),
            ..Default::default()
        };
        let control = Arc::new(Control::new(self.clock.clone()));
        let mut data = json!({
            "account_id":self.account_id,"instance_id":self.instance,"execution_id":key,
            "command_id":request.command_id,"kind":command.kind,"created_at":timestamp,"broker_type":self.broker_type,
            "trigger_source":if clear {"empty_positions"} else {request.trigger_source.as_str()},
            "supplement_step_id":request.supplement_step_id,"algorithm":self.admission_algorithm(clear),
        });
        if request.supplement_step_id.is_some() {
            market.stamp(self, &mut data);
            data["created_at"] = data["now"].clone();
        }
        match db::accept(&self.path, &data) {
            Ok(Value::Bool(true)) => (),
            Ok(_) => return Err(Error::busy("账户已有未收尾执行")),
            Err(error)
                if error.code == "SCHEDULE_STOPPED" || error.code == "SUPPLEMENT_NOT_RUNNABLE" =>
            {
                if error.code == "SCHEDULE_STOPPED" {
                    self.stop_schedule(None);
                }
                return Err(Error::busy("调度请求已失效"));
            }
            Err(error) => return Err(error.into()),
        }
        if clear {
            self.stop_schedule(data["created_at"].as_str());
        }
        self.catalog.last_execution(progress.changed_at.clone());
        *self.execution.lock().unwrap() = Some(Execution {
            progress,
            control: control.clone(),
        });
        self.execution_changed();
        let account = self.clone();
        let execution_id = key.clone();
        tokio::spawn(async move {
            let ready = if market.allows(account.clock.shanghai()) {
                tokio::select! {
                    biased;
                    _ = control.cancelled.notified() => control.checkpoint(None),
                    result = account.quota.ready() => result,
                }
            } else {
                Ok(())
            };
            let result = account
                .blocking(move |account| account.run_execution(&key, market, ready, control))
                .await;
            if let Err(error) = result {
                account.stop(false);
                eprintln!("账户执行未能收尾 {error:?}");
            }
            *account.execution.lock().unwrap() = None;
            drop(slot);
            account.execution_changed();
        });
        Ok(pb::ExecutionAccepted { execution_id })
    }

    fn execution_changed(&self) {
        self.watch.notify(Topic::Execution);
        self.wake();
    }

    pub fn progress(&self, key: &str, phase: &str) {
        const PHASES: [&str; 5] = ["triggered", "snapshot", "planning", "executing", "settling"];
        let index = |name: &str| PHASES.iter().position(|p| *p == name);
        let changed = self.clock.now();
        let mut current = self.execution.lock().unwrap();
        if let Some(run) = current
            .as_mut()
            .filter(|e| e.progress.execution_id.as_deref() == Some(key))
        {
            if index(phase) > index(&run.progress.phase) {
                run.progress.phase = phase.to_string();
                run.progress.changed_at = changed;
                self.watch.notify(Topic::Execution);
            }
        }
    }

    pub(super) async fn terminate_active(self: &Arc<Self>) -> Result<()> {
        let guard = self.terminating.clone().lock_owned().await;
        let pending = self.admission.clone().lock_owned().await;
        let key = self
            .execution
            .lock()
            .unwrap()
            .as_ref()
            .and_then(|e| e.progress.execution_id.clone());
        if let Some(key) = key {
            self.blocking(move |account| {
                let _locks = (guard, pending);
                account.cancel(pb::TerminateRequest {
                    execution_id: Some(key),
                    mode: 1,
                    reason: Some("主进程已退出".into()),
                })?;
                Ok(())
            })
            .await?;
        }
        Ok(())
    }

    pub(super) async fn terminate(
        self: Arc<Self>,
        request: pb::TerminateRequest,
        web: bool,
    ) -> Result<pb::Termination> {
        if web && (request.execution_id.is_some() || !matches!(request.mode, 0 | 1)) {
            return Err(Error::invalid("终止账户执行参数无效"));
        }
        let guard = self
            .terminating
            .clone()
            .try_lock_owned()
            .map_err(|_| Error::busy("正在终止账户执行"))?;
        let pending = self.admission.clone().lock_owned().await;
        let result = self
            .blocking(move |account| {
                let _locks = (guard, pending);
                if web {
                    account.current()?;
                }
                account.cancel(request)
            })
            .await;
        self.schedule.lock().unwrap().invalidate_pending();
        self.wake();
        self.watch.notify(Topic::Execution);
        result
    }

    fn cancel(&self, request: pb::TerminateRequest) -> Result<pb::Termination> {
        let mode = match request.mode {
            0 => "graceful",
            1 => "cancel_pending",
            _ => return Err(Error::invalid("终止模式无效")),
        };
        let mut reply = pb::Termination::default();
        let selected = if let Some(key) = &request.execution_id {
            let row = self.receipt(key)?;
            if row.is_null() {
                return Err(Error::missing("账户没有此执行"));
            }
            vec![row]
        } else {
            let selected = self.open_receipts()?;
            reply.supplements_cancelled = self.cancel_groups(
                request
                    .reason
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .unwrap_or("terminated"),
                None,
            )?;
            selected
        };
        for row in selected {
            let running = row["status"] == "RUNNING";
            let state = if running {
                self.cancel_receipt(&row, request.reason.as_deref(), mode)?
            } else {
                row
            };
            if state["status"] == "TERMINATING" || (running && state["status"] == "TERMINATED") {
                {
                    let mut current = self.execution.lock().unwrap();
                    if let Some(run) = current.as_mut().filter(|e| {
                        e.progress.execution_id.as_deref() == state["execution_id"].as_str()
                    }) {
                        run.progress.status = "TERMINATING".into();
                        run.control.terminate(
                            state["terminate_mode"].as_str().unwrap_or(mode),
                            state["cancel_reason"].as_str(),
                        );
                    }
                }
            }
            if reply.execution_id.is_none() {
                reply.execution_id = state["execution_id"].as_str().map(String::from);
                reply.status = state["status"].as_str().map(String::from);
            }
        }
        Ok(reply)
    }

    pub fn disconnect_execution(&self, reason: String) {
        if let Some(run) = self.execution.lock().unwrap().as_ref() {
            run.control.disconnect(reason);
        }
    }

    fn run_execution(
        &self,
        key: &str,
        market: Market,
        ready: Result<()>,
        control: Arc<Control>,
    ) -> Result<()> {
        let row = self.receipt(key)?;
        if row.is_null() {
            return Err(Error::internal("找不到已受理的执行"));
        }
        if row["status"] != "RUNNING" || !row["started_at"].is_null() {
            return Ok(());
        }
        let mut trade = trade::Trade::new(self, &row, control);
        trade.run(market, ready)
    }
}

pub(super) fn register(m: &pyo3::Bound<'_, pyo3::types::PyModule>) -> pyo3::PyResult<()> {
    use pyo3::{types::PyModuleMethods, wrap_pyfunction};
    m.add_function(wrap_pyfunction!(output::session_closed_scope, m)?)?;
    m.add_function(wrap_pyfunction!(output::normal_session_skip, m)?)?;
    m.add_function(wrap_pyfunction!(output::execution_outcome, m)?)?;
    m.add_function(wrap_pyfunction!(output::record_conclusion, m)?)?;
    m.add_function(wrap_pyfunction!(output::is_success_status, m)?)?;
    m.add_class::<feed::PyFeed>()?;
    m.add_function(wrap_pyfunction!(request::position_targets, m)?)?;
    m.add_function(wrap_pyfunction!(request::prepare_execution, m)?)?;
    m.add_function(wrap_pyfunction!(request::product_deadlines, m)?)?;
    m.add_function(wrap_pyfunction!(engine::volume_bounds, m)?)?;
    m.add_class::<engine::PyCommand>()?;
    m.add_class::<engine::PyOrderState>()?;
    m.add_class::<engine::PyProgress>()?;
    m.add_function(wrap_pyfunction!(executor::preview_weights, m)?)?;
    m.add_function(wrap_pyfunction!(executor::closed_result, m)?)?;
    m.add_function(wrap_pyfunction!(output::stage_execution, m)?)?;
    m.add_function(wrap_pyfunction!(executor::clear_targets, m)?)?;
    m.add_function(wrap_pyfunction!(executor::futures_scope, m)?)?;
    m.add_class::<executor::Executor>()?;
    m.add_class::<context::Leg>()?;
    m.add_function(wrap_pyfunction!(commands::cancel_all_orders, m)?)?;
    m.add_class::<executor::PySweep>()?;
    Ok(())
}
