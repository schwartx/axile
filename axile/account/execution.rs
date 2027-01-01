//! 手动、定时、补发共用一条路径。占位发生在第一次等待之前，回执提交后交易独立于 RPC。
mod commands;
pub mod executor;
pub mod feed;
pub mod output;
pub(super) use feed::Streams;
mod control;
pub mod driver;
pub mod native;
pub(crate) mod planning;
pub mod pricing;
mod trade;
pub(crate) use control::Control;
pub use trade::normalize;
mod records;

use super::{db, id, pb, Account, Error, Permit, Result, Topic};
use super::{
    ledger::{self, Ledger},
    price,
    quota::dispatch,
};
use axile_accounting::market::MarketSession;
use serde_json::{json, Value};
use std::{collections::HashSet, sync::Arc};

pub(super) struct Execution {
    pub progress: pb::Progress,
    control: Arc<Control>,
    pub(super) takeovers: axile_storage::conditional::Takeovers,
}

impl Execution {
    pub(super) fn authorize(&self, symbol: &str) -> Result<()> {
        self.control.checkpoint(None)?;
        if self.takeovers.symbols.contains(symbol) {
            return Err(Error::unavailable("原任务已被条件单接管"));
        }
        Ok(())
    }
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
                || request.forbidden_session.is_some()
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
    pub(super) fn with_execution<T>(
        &self,
        key: &str,
        f: impl FnOnce(&mut Execution) -> T,
    ) -> Result<T> {
        let mut current = self.execution.lock().unwrap();
        let active = current
            .as_mut()
            .filter(|e| e.progress.execution_id.as_deref() == Some(key))
            .ok_or_else(|| Error::busy("执行已切换"))?;
        Ok(f(active))
    }

    fn active_executor(&self, key: &str) -> Result<(Arc<Control>, Arc<executor::Executor>)> {
        let control = self.with_execution(key, |e| e.control.clone())?;
        let executor = control
            .executor
            .lock()
            .unwrap()
            .upgrade()
            .ok_or_else(|| Error::busy("执行尚未启动或已经结束"))?;
        Ok((control, executor))
    }

    // 落库后先更新本轮接管集合。定量前尚无执行腿，计划回执会重放该集合。
    pub(super) fn preempt_execution(&self, groups: Vec<(String, HashSet<String>)>) {
        let mut current = self.execution.lock().unwrap();
        let Some(active) = current
            .as_mut()
            .filter(|e| e.progress.kind != "clear_positions")
        else {
            return;
        };
        let Some(run) = active.progress.execution_id.clone() else {
            return;
        };
        let taken = &mut active.takeovers;
        let mut added = Vec::new();
        for (symbol, runs) in groups {
            if !taken.executions.is_disjoint(&runs) && taken.symbols.insert(symbol.clone()) {
                added.push(symbol);
            }
        }
        drop(current);
        if added.is_empty() {
            return;
        }
        if let Ok((control, executor)) = self.active_executor(&run) {
            let mut driver = executor.driver();
            for symbol in added {
                driver.preempt(&symbol);
            }
            control.wake.notify_one();
        }
    }

    pub(super) fn execution_cleaning(
        &self,
        run: &str,
        key: &axile_accounting::resident::Key,
    ) -> bool {
        self.active_executor(run).is_ok_and(|(_, executor)| {
            executor
                .driver()
                .cleaning_order(&executor.ledger.lock(), key)
        })
    }

    /// 仅供账户内已授权的触发源使用。执行编号必须与触发时观察到的编号相同。
    pub fn request_reduction(
        &self,
        key: &str,
        request: axile_accounting::engine::ExecutionRequest,
    ) -> Result<bool> {
        let (control, executor) = self.active_executor(key)?;
        let mut driver = executor.driver();
        let book = executor.ledger.lock();
        control.checkpoint(book.interruption())?;
        let new = driver.request_reduction(&book, key, request)?;
        control.wake.notify_one();
        Ok(new)
    }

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
        scheduled: Option<MarketSession>,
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
        if !clear {
            self.require_portfolio()?;
        }
        let key = id();
        let market = match scheduled {
            Some(m) => m,
            None => self.market(self.clock.shanghai(), clear),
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
            "command_id":request.command_id,"kind":command.kind,"created_at":timestamp,"broker_type":self.plugin.id(),
            "trigger_source":if clear {"empty_positions"} else {request.trigger_source.as_str()},
            "supplement_step_id":request.supplement_step_id,"algorithm":self.admission_algorithm(clear),
        });
        if request.supplement_step_id.is_some() {
            self.stamp_market(&market, &mut data);
            data["created_at"] = data["now"].clone();
        }
        // 整户清仓先等已经进入发送区的常驻回执，撤销授权后才允许后续命令检查。
        let gate = clear.then(|| self.residents.gate.blocking_write());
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
            self.residents.stop_for_clear();
        }
        drop(gate);
        *self.execution.lock().unwrap() = Some(Execution {
            progress,
            control: control.clone(),
            takeovers: axile_storage::conditional::Takeovers::new(&key),
        });
        self.execution_changed();
        let account = self.clone();
        let execution_id = key.clone();
        let op = super::trace::Operation::new(account.account_id, key.clone(), "execution");
        tokio::spawn(async move {
            op.scope(async move {
                // @trace $受理执行
                trace!(clear);
                let result = account
                    .blocking(move |account| {
                        if clear {
                            account.conditional_clear(&key)?;
                        }
                        account.run_execution(&key, market, control)?;
                        if clear {
                            account.retire_cleared_assignments()?;
                        }
                        account.skip_busy_schedule()
                    })
                    .await;
                if result.is_err() {
                    account.stop(false);
                    // @trace 执行收尾失败
                    trace!();
                }
                *account.execution.lock().unwrap() = None;
                drop(slot);
                account.execution_changed();
                if clear {
                    account.residents.refresh();
                }
            })
            .await
        });
        Ok(pb::ExecutionAccepted { execution_id })
    }

    fn execution_changed(&self) {
        self.conditional.wake.notify_one();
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
                // @trace $执行阶段
                trace!(phase);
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

    pub(super) fn orders_changed(&self) {
        if self
            .residents
            .orders
            .load(std::sync::atomic::Ordering::Acquire)
            || self.simulation_stream().is_some()
        {
            self.residents.refresh();
        }
        self.activity_changed();
        self.balances_changed();
        if let Some(run) = self.execution.lock().unwrap().as_ref() {
            run.control.wake.notify_one();
        }
    }

    pub fn disconnect_execution(&self, reason: String) {
        if let Some(run) = self.execution.lock().unwrap().as_ref() {
            run.control.disconnect(reason);
        }
    }

    fn run_execution(&self, key: &str, market: MarketSession, control: Arc<Control>) -> Result<()> {
        let row = self.receipt(key)?;
        if row.is_null() {
            return Err(Error::internal("找不到已受理的执行"));
        }
        if row["status"] != "RUNNING" || !row["started_at"].is_null() {
            return Ok(());
        }
        let mut trade = trade::Trade::new(self, &row, control);
        trade.run(market)
    }
}
