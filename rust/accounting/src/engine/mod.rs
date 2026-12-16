//! 单账户执行。外部请求只在 advance 返回后发出，任何异步完成均须匹配本轮票号。
mod orders;
mod progress;
mod results;
mod stop;
mod targets;
pub use stop::{Cancellation, Cleanup};

use crate::execution::{same, Positions};
use crate::resident::{invalid, runtime, Key, LedgerResult, Resident};
pub use orders::{position_side, Condition, Intent, OrderView, PositionView, Submission};
pub use results::{EvidenceView, ResultRow, Summary};
use std::collections::{HashMap, HashSet, VecDeque};
pub use targets::{futures_scope, Candidate, Input, Targets};
pub type Projection = Vec<(f64, crate::sizing::Size)>;
pub type Rejection = (String, Option<f64>, String, String, bool);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Stage {
    Plan,
    Sweep,
    Review,
    Replan,
    Reduce,
    Refresh,
    Reprice,
    Open,
    Settle,
    Finish,
    Stopping,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Queue {
    Reduce(bool),
    Open,
    Finished,
}

/// 交易所上下限、计价格点与最小金额是外部规则。实际可用量每次都从账本重算。
#[derive(Default)]
pub struct Rules {
    pub offset: bool,
    pub dual: bool,
    pub stock: bool,
    pub protect: bool,
    pub clear: bool,
    pub step: Option<f64>,
    pub min_notional: f64,
    pub min_quantity: Option<f64>,
    pub tick: Option<f64>,
    pub limit: (Option<u64>, Option<u64>),
    pub market: (Option<u64>, Option<u64>),
    pub close: Option<crate::futures::Policy>,
}

pub struct Plan {
    pub symbol: String,
    pub pricing: crate::sizing::Specification,
    pub session: Option<(String, String)>,
    pub rules: Rules,
    pub option: bool,
}

#[derive(Debug, Clone)]
pub struct Failure {
    pub code: String,
    pub message: String,
    pub blocked: bool,
    pub retry_after: Option<f64>,
}
impl Failure {
    pub fn blocked(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            blocked: true,
            retry_after: None,
        }
    }
    fn failed(message: impl Into<String>) -> Self {
        Self {
            code: "COMMON.EXECUTION.ERROR".into(),
            message: message.into(),
            blocked: false,
            retry_after: None,
        }
    }
}

impl From<crate::resident::Error> for Failure {
    fn from(value: crate::resident::Error) -> Self {
        use crate::resident::Error::*;
        match value {
            Invalid(m) | Runtime(m) => Self::blocked("COMMON.POSITION.UNCONFIRMED", m),
        }
    }
}

pub enum Action {
    Plan(Vec<Candidate>),
    CheckOrders,
    QueryOrders,
    Cancel(Key, bool),
    Reconcile(Key),
    Trades(Key),
    Review,
    Subscribe(Vec<String>),
    Launch,
    Submit(Submission),
    SaveOrders(Option<f64>, Option<f64>, Vec<(u64, EvidenceView)>),
    RefreshCash,
    Exercise(String, u64, bool),
    QueryExercise(String),
    Cleanup(Cleanup, f64),
    Stop(bool, Vec<Cancellation>),
}

pub struct Command {
    pub ticket: u64,
    pub symbol: String,
    pub leg: u64,
    pub action: Action,
}

#[derive(Default)]
pub struct Reply {
    pub failure: Option<Failure>,
    pub id: Option<String>,
    pub plans: Option<Vec<Plan>>,
    pub rejections: Vec<Rejection>,
    pub exercise_status: Option<String>,
}

pub struct Notice {
    pub ticket: u64,
    pub status: &'static str,
    pub handle: u64,
    pub error: Option<Failure>,
    pub trade: Option<crate::activity::TradeRow>,
}

#[derive(Default)]
pub struct Batch {
    pub commands: Vec<Command>,
    pub completed: Vec<Notice>,
    pub wake: Option<f64>,
    pub finished: bool,
}

impl Batch {
    fn by(&mut self, at: f64) {
        if at.is_finite() {
            self.wake = Some(self.wake.map_or(at, |t| at.min(t)));
        }
    }
    fn resolve(&mut self, ticket: u64, status: &'static str, handle: u64) {
        if ticket != 0 {
            self.completed.push(Notice {
                ticket,
                status,
                handle,
                error: None,
                trade: None,
            });
        }
    }
    fn reject(&mut self, ticket: u64, error: Failure) {
        if ticket != 0 {
            self.completed.push(Notice {
                ticket,
                status: "error",
                handle: 0,
                error: Some(error),
                trade: None,
            });
        }
    }
}

#[derive(PartialEq, Eq)]
enum LeaveOrder {
    Retain,
    CancelUnconfirmed,
}

#[derive(Default)]
struct Leg {
    id: u64,
    start: f64,
    started: f64,
    buy: bool,
    side_goal: Option<f64>,
    returned: bool,
    leave: std::collections::HashMap<u64, LeaveOrder>,
    waits: Vec<orders::Wait>,
    operations: VecDeque<orders::Operation>,
    market_volume: Option<f64>,
    market_counter: Option<(i64, f64)>,
    fills_read: HashSet<usize>,
    exercise_done: bool,
    next_check: Option<f64>,
}

struct Job {
    symbol: String,
    rules: Rules,
    option: bool,
    queue: Queue,
    leg: Leg,
    pending: Option<u64>,
    error: Option<Failure>,
    resting: bool,
    opening: Option<f64>,
    persist_failed: bool,
}

impl Job {
    fn managed(&self) -> bool {
        self.rules.offset && (self.rules.clear || self.rules.protect)
    }
    fn target(&self, book: &Resident) -> f64 {
        self.leg.side_goal.unwrap_or_else(|| {
            book.session.execution.symbols[&self.symbol]
                .target()
                .unwrap()
        })
    }
    fn run(&self, stage: Stage) -> bool {
        matches!(
            (stage, self.queue),
            (Stage::Reduce, Queue::Reduce(_)) | (Stage::Open, Queue::Open)
        )
    }
    fn fail(&mut self, error: Failure) {
        self.error.get_or_insert(error);
        self.queue = Queue::Finished;
    }
}

pub struct Driver {
    stage: Stage,
    jobs: Vec<Job>,
    pending: Option<u64>,
    deadline: Option<f64>,
    parallel: usize,
    previous: bool,
    clearing: bool,
    prechecked: bool,
    persist: bool,
    replan: bool,
    reduced: bool,
    subscribed: bool,
    unresolved: Positions,
    targets: Targets,
    rejections: Vec<Rejection>,
    refresh_error: Option<Failure>,
    stop: Option<bool>,
    shutdown: Option<stop::Shutdown>,
    sweep: Option<progress::Sweep>,
    quota_waits: HashMap<u64, (Option<Key>, f64)>,
}
impl Driver {
    fn job(&self, leg: u64) -> LedgerResult<&Job> {
        self.jobs
            .iter()
            .find(|j| j.leg.id == leg && leg != 0)
            .ok_or_else(|| runtime("算法执行已结束或已切换"))
    }
    fn job_mut(&mut self, leg: u64) -> LedgerResult<&mut Job> {
        self.jobs
            .iter_mut()
            .find(|j| j.leg.id == leg && leg != 0)
            .ok_or_else(|| runtime("算法执行已结束或已切换"))
    }
    fn issue(&mut self, book: &mut Resident, action: Action, batch: &mut Batch) {
        let ticket = book.ticket();
        self.pending = Some(ticket);
        batch.commands.push(Command {
            ticket,
            symbol: String::new(),
            leg: 0,
            action,
        });
    }
}

impl Resident {
    pub fn start_engine(
        &mut self,
        execution: &str,
        deadline: Option<f64>,
        (previous, clearing, prechecked, persist): (bool, bool, bool, bool),
        parallel: usize,
        targets: Targets,
    ) -> LedgerResult<()> {
        self.require_execution(Some(execution))?;
        let slot = &mut self.session.execution.driver;
        if parallel == 0 {
            return Err(invalid("渠道并发限制无效"));
        }
        if slot.is_some() {
            return Err(runtime("账户执行引擎已启动"));
        }
        *slot = Some(Driver {
            stage: Stage::Plan,
            jobs: vec![],
            pending: None,
            deadline,
            parallel,
            previous,
            clearing,
            prechecked,
            persist,
            replan: false,
            reduced: false,
            subscribed: false,
            unresolved: Positions::new(),
            targets,
            rejections: vec![],
            refresh_error: None,
            stop: None,
            shutdown: None,
            sweep: None,
            quota_waits: HashMap::new(),
        });
        Ok(())
    }

    fn driver(&self, run: &str) -> LedgerResult<&Driver> {
        if self.execution() != Some(run) {
            return Err(runtime("账户执行已切换"));
        }
        self.session
            .execution
            .driver
            .as_ref()
            .ok_or_else(|| runtime("执行引擎未启动"))
    }

    // 暂取调度器仅用于在同一 Rust 调用内互斥访问账本；不跨越 PyO3 边界。
    fn with_driver<T>(
        &mut self,
        run: &str,
        op: impl FnOnce(&mut Driver, &mut Resident) -> LedgerResult<T>,
    ) -> LedgerResult<T> {
        self.driver(run)?;
        let mut driver = self.session.execution.driver.take().unwrap();
        let result = op(&mut driver, self);
        self.session.execution.driver = Some(driver);
        result
    }
    pub fn advance(&mut self, run: &str, now: f64) -> LedgerResult<Batch> {
        self.with_driver(run, |driver, book| driver.advance(book, now))
    }
    /// 额度仍由账户队列分配。这里用同一命令票据等下一次评估、原单终态或操作截止。
    pub fn park_command(
        &mut self,
        run: &str,
        cmd: &Command,
        now: f64,
        wait_ms: Option<u64>,
    ) -> LedgerResult<()> {
        self.with_driver(run, |d, _| {
            let mut until = d.deadline.unwrap_or(f64::INFINITY);
            if cmd.leg != 0 {
                let job = d.job(cmd.leg)?;
                if let Some(op) = job.leg.operations.front() {
                    until = if op.result.is_some() {
                        now
                    } else {
                        until.min(op.deadline)
                    };
                }
            }
            if let Some(delay) = wait_ms {
                until = until.min(now + delay as f64 / 1000.);
            }
            let key = match &cmd.action {
                Action::Cancel(k, _) => Some(k.clone()),
                _ => None,
            };
            d.quota_waits.insert(cmd.ticket, (key, until));
            Ok(())
        })
    }
    pub fn respond(
        &mut self,
        run: &str,
        cmd: &Command,
        reply: Reply,
        now: f64,
    ) -> LedgerResult<Projection> {
        self.with_driver(run, |d, book| {
            d.quota_waits.remove(&cmd.ticket);
            if cmd.leg == 0 {
                if d.pending != Some(cmd.ticket) {
                    return Err(runtime("失效的账户操作回执"));
                }
                d.pending = None;
                if d.stop.is_some()
                    && !matches!(&cmd.action, Action::Cleanup(..) | Action::Stop(..))
                {
                    return Ok(vec![]);
                }
                return d.complete(book, &cmd.action, reply);
            }
            let job = d.job_mut(cmd.leg)?;
            if job.pending != Some(cmd.ticket) {
                return Err(runtime("失效的品种操作回执"));
            }
            job.pending = None;
            job.complete(book, &cmd.action, reply, now)?;
            Ok(vec![])
        })
    }
    pub fn strategy_finished(
        &mut self,
        run: &str,
        leg: u64,
        failure: Option<Failure>,
    ) -> LedgerResult<()> {
        self.with_driver(run, |d, _| {
            let job = d.job_mut(leg)?;
            job.leg.returned = true;
            job.leg.waits.clear();
            if let Some(f) = failure {
                job.error.get_or_insert(f);
            }
            Ok(())
        })
    }
    pub fn stop_engine(&mut self, run: &str, cancel: bool) -> LedgerResult<()> {
        self.with_driver(run, |d, _| {
            d.stop.get_or_insert(cancel);
            Ok(())
        })
    }
    /// 报撤进入额度队列、重新获准和实际发送共用同一份意图。已终态的撤单无需再发。
    pub fn check_command(
        &self,
        run: &str,
        leg: u64,
        ticket: u64,
        now: f64,
        cancel: Option<&Key>,
        place_wait: Option<f64>,
    ) -> Result<bool, Failure> {
        let d = self.driver(run)?;
        let limit = d.deadline.unwrap_or(f64::INFINITY);
        if let Some(key) = cancel {
            if self.session.is_terminal(key) {
                return Ok(false);
            }
            if leg == 0 && d.pending == Some(ticket) && d.stop.is_none() {
                return Self::budget(limit, now).map(|_| true);
            }
        }
        let job = d.job(leg)?;
        let op = job.leg.operations.front().filter(|op| op.result.is_none());
        let Some(op) = op.filter(|_| job.pending == Some(ticket) && d.stop.is_none()) else {
            return Err(Failure::blocked(
                "COMMON.EXECUTION.CANCELLED",
                "发送意图已失效",
            ));
        };
        if cancel.is_none() && job.leg.returned {
            return Err(Failure::blocked("COMMON.EXECUTION.CANCELLED", "策略已退出"));
        }
        let remaining = Self::budget(op.deadline.min(limit), now)?;
        // 预判只保护原挂单，不预占未来额度。提交替换单仍走实时风控。
        if let Some(wait) = place_wait.filter(|w| *w >= remaining) {
            let mut error = Failure::blocked(
                "COMMON.ACCOUNT_CONTROL.REPLACE_DEFERRED",
                "下单额度在改价截止前不可用，未撤原单",
            );
            error.retry_after = wait.is_finite().then_some(wait);
            return Err(error);
        }
        if cancel.is_none() {
            if let Some((id, fill)) = op.replacing.as_ref() {
                let key = (job.symbol.clone(), id.clone());
                let o = self.account.orders[&key].read();
                if !o.terminal()
                    || !o.aligned()
                    || !crate::execution::same_fill(o.effective(), *fill)
                {
                    return Err(runtime("撤单后成交变化，补单额度已失效").into());
                }
            }
            self.check_submission(&job.symbol)?;
        }
        Ok(true)
    }
    fn budget(deadline: f64, now: f64) -> Result<f64, Failure> {
        if now >= deadline {
            return Err(Failure::blocked(
                "COMMON.EXECUTION.TIMEOUT",
                "操作已超过截止时间",
            ));
        }
        Ok(deadline - now)
    }
    pub fn engine_deadline(&self, run: &str) -> LedgerResult<Option<f64>> {
        Ok(self.driver(run)?.deadline)
    }
}
