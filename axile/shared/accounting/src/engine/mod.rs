//! 单账户执行。外部请求只在 advance 返回后发出，任何异步完成均须匹配本轮票号。
mod direct;
pub use direct::{DirectSpec, OrderPrice, OrderRequest, OrderSide, TradingLimits};
mod flow;
mod orders;
mod progress;
mod reduction;
mod trading;
pub use reduction::{ExecutionRequest, Reduction};
pub use trading::{
    OrderOwner, PluginInstanceId, PositionSide, TargetUpdate, TradingApi, TradingEvent,
    TradingPermission,
};
mod results;
mod stop;
mod targets;
use crate::order_state::Gap;
pub use progress::Sweep;
pub use stop::{Cancellation, Cleanup};

use crate::control::Risk;
use crate::execution::same;
use crate::resident::{invalid, runtime, Key, LedgerResult, Resident};
pub use orders::{
    position_side, stock_order_quantity, Condition, DirectPlan, Intent, OrderView, PositionView,
    QuoteRequest, Submission, Watch,
};
pub use results::{ResultRow, Summary};
use std::collections::{HashMap, HashSet, VecDeque};
pub use targets::{
    futures_scope, pricing_rejection, session_end, Candidate, Deadlines, Input, PricingIssue,
    Targets,
};
#[derive(Default)]
struct PlanEvidence {
    pub strategy: bool,
    pub sizing: Option<crate::sizing::Sizing>,
}
pub type Rejection = (String, Option<f64>, String, String, bool);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Stage {
    Direct,
    Plan,
    Sweep,
    AfterSweep,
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
    Protect,
    Open,
    Finished,
}

#[derive(Clone, Copy)]
pub struct OrderLots {
    pub step: f64,
    pub minimum: crate::sizing::QuantityMinimum,
    pub max: Option<f64>,
}

/// 交易所上下限、计价格点与最小金额是外部规则。实际可用量每次都从账本重算。
#[derive(Default)]
pub struct Rules {
    pub offset: bool,
    pub dual: bool,
    pub side_targets: Option<(f64, f64)>,
    pub stock: bool,
    pub stock_lot: Option<(u32, u32)>,
    pub lots: Option<[OrderLots; 2]>,
    pub clear: bool,
    pub step: Option<f64>,
    pub min_notional: f64,
    pub min_quantity: crate::sizing::QuantityMinimum,
    pub tick: Option<f64>,
    pub limit: (Option<u64>, Option<u64>),
    pub market: (Option<u64>, Option<u64>),
    pub open_limit: (Option<u64>, Option<u64>),
    pub open_market: (Option<u64>, Option<u64>),
    pub close: Option<crate::futures::Policy>,
}

pub struct Plan {
    pub symbol: String,
    pub pricing: crate::sizing::Specification,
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
    /// 生成执行计划
    Plan(Vec<Candidate>),
    /// 检查未完成委托
    CheckOrders,
    /// 查询委托
    QueryOrders,
    /// 撤销委托
    Cancel(Key, bool),
    /// 核对委托
    Reconcile(Key),
    /// 查询逐笔成交
    Trades(Key),
    /// 订阅行情
    Subscribe(Vec<String>),
    /// 启动策略
    Launch,
    /// 提交委托
    Submit(Submission),
    /// 刷新可用资金
    RefreshCash,
    /// 行权
    Exercise(String, u64, bool),
    /// 查询行权状态
    QueryExercise(String),
    /// 清理执行
    Cleanup(Cleanup),
    /// 停止执行
    Stop(bool, Vec<Cancellation>),
}

pub struct Command {
    pub ticket: u64,
    pub symbol: String,
    pub leg: u64,
    pub action: Action,
}

impl Command {
    pub fn requires_valuation(&self) -> bool {
        matches!(&self.action,Action::Exercise(action,_,true) if action=="exercise")
    }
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
    pub interrupts: Vec<u64>,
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
    start: f64,
    started: f64,
    buy: bool,
    side_goal: Option<f64>,
}

#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum Retirement {
    #[default]
    Active,
    Reduction,
    Protection,
}

/// 实例独占的委托、等待与逐笔游标，不包含调仓目标和定量规则。
#[derive(Default)]
struct OrderSession {
    id: u64,
    returned: bool,
    retirement: Retirement,
    leave: std::collections::HashMap<u64, LeaveOrder>,
    waits: Vec<orders::Wait>,
    operations: VecDeque<orders::Operation>,
    fills_read: HashSet<usize>,
    next_check: Option<f64>,
}

impl OrderSession {
    fn retiring(&self) -> bool {
        self.retirement != Retirement::Active
    }
    fn preempted(&self) -> bool {
        self.retirement == Retirement::Protection
    }
}

struct TradingInstance {
    symbol: String,
    rules: Rules,
    permission: TradingPermission,
    option: bool,
    exercise_done: bool,
    orders: OrderSession,
    pending: Option<u64>,
    error: Option<Failure>,
    resting: bool,
    request_id: Option<String>,
}

impl TradingInstance {
    fn new(symbol: String, rules: Rules, permission: TradingPermission, option: bool) -> Self {
        Self {
            symbol,
            rules,
            permission,
            option,
            exercise_done: false,
            orders: OrderSession::default(),
            pending: None,
            error: None,
            resting: false,
            request_id: None,
        }
    }
}

#[derive(Default)]
struct TargetExecution {
    plan: crate::execution::SymbolExecution,
    leg: Leg,
}

struct Job {
    instance: TradingInstance,
    target: TargetExecution,
    queue: Queue,
    opening: Option<f64>,
    reduction: Option<Reduction>,
}

impl Rules {
    /// 组合使用定量后的步长，自主委托直接使用合约步长。两者共用数量和金额门槛。
    pub fn apply_sizing(&mut self, spec: &crate::sizing::Specification, step: Option<f64>) {
        self.step = if self.offset || self.stock {
            Some(1.)
        } else if self.side_targets.is_some() {
            spec.4.or(step)
        } else {
            step
        };
        self.min_quantity = if self.offset {
            Default::default()
        } else {
            spec.6
        };
        // 审计证据会折算计价币，发送校验必须与委托价格使用同一原币。
        self.min_notional = spec.7.unwrap_or(0.);
    }

    fn managed(&self) -> bool {
        self.offset && (self.clear || self.close.as_ref().is_some_and(|policy| policy.protect))
    }
}

impl TargetExecution {
    fn target(&self) -> f64 {
        self.leg
            .side_goal
            .unwrap_or_else(|| self.plan.target().unwrap())
    }
}

impl Job {
    fn run(&self, stage: Stage) -> bool {
        matches!(
            (stage, self.queue),
            (Stage::Reduce, Queue::Reduce(_))
                | (Stage::Open, Queue::Open)
                | (Stage::Open | Stage::Reduce, Queue::Protect)
        )
    }
    fn fail(&mut self, error: Failure) {
        self.instance.error.get_or_insert(error);
        self.queue = Queue::Finished;
    }
}

#[derive(Default)]
pub struct Start {
    pub targets: Targets,
    pub clearing: bool,
}

pub enum ExecutionMode {
    Portfolio(Start),
    Direct(Vec<DirectSpec>),
}
impl From<Start> for ExecutionMode {
    fn from(start: Start) -> Self {
        Self::Portfolio(start)
    }
}

pub struct Driver {
    generation: u64,
    run: String,
    owner: u64,
    stage: Stage,
    jobs: Vec<Job>,
    retained: std::collections::BTreeMap<String, (f64, f64)>,
    handoff: bool,
    direct: Vec<direct::DirectInstance>,
    pending: Option<u64>,
    deadline: Option<f64>,
    parallel: usize,
    clearing: bool,
    prechecked: bool,
    replan: bool,
    reduced: bool,
    subscribed: Option<Stage>,
    subscription_dirty: bool,
    interrupts: Vec<u64>,
    targets: Option<Targets>,
    evidence: HashMap<String, PlanEvidence>,
    rejections: Vec<Rejection>,
    refresh_error: Option<Failure>,
    stop: Option<bool>,
    shutdown: Option<stop::Shutdown>,
    sweep: Option<progress::Sweep>,
    control: String,
    dispatching: HashMap<u64, (crate::control::Ticket, Option<String>, bool)>,
    quota_deadline: Option<f64>,
    quota_watch: bool,
    quota_waits: std::collections::BTreeMap<crate::control::Ticket, Command>,
}
impl Driver {
    /// Reserved from the same ticket sequence as strategy legs.
    pub fn owner(&self) -> u64 {
        self.owner
    }
    fn instances(&self) -> impl Iterator<Item = &TradingInstance> {
        self.jobs
            .iter()
            .map(|j| &j.instance)
            .chain(self.direct.iter().map(|d| &d.instance))
    }
    fn instance(&self, id: u64) -> LedgerResult<&TradingInstance> {
        self.instances()
            .find(|i| id != 0 && i.orders.id == id)
            .ok_or_else(|| runtime("交易实例已结束或已切换"))
    }
    fn instance_mut(&mut self, id: u64) -> LedgerResult<&mut TradingInstance> {
        self.jobs
            .iter_mut()
            .map(|j| &mut j.instance)
            .chain(self.direct.iter_mut().map(|d| &mut d.instance))
            .find(|i| id != 0 && i.orders.id == id)
            .ok_or_else(|| runtime("交易实例已结束或已切换"))
    }
    fn targets(&self) -> LedgerResult<&Targets> {
        self.targets
            .as_ref()
            .ok_or_else(|| runtime("自主交易没有调仓目标"))
    }
    fn target_job(&self, leg: u64) -> LedgerResult<&Job> {
        self.jobs
            .iter()
            .find(|j| leg != 0 && j.instance.orders.id == leg)
            .ok_or_else(|| runtime("当前实例没有调仓目标"))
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

impl Driver {
    pub fn start_engine(
        book: &mut Resident,
        risk: &Risk,
        execution: &str,
        deadline: Option<f64>,
        prechecked: bool,
        parallel: usize,
        mode: impl Into<ExecutionMode>,
        control: String,
    ) -> LedgerResult<Self> {
        book.require_execution(Some(execution))?;
        risk.control(&control)?;
        if parallel == 0 {
            return Err(invalid("交易接口并发限制无效"));
        }
        if book.session.execution.command_owner.is_some() {
            return Err(runtime("账户执行引擎已启动"));
        }
        let (stage, targets, clearing, direct) = match mode.into() {
            ExecutionMode::Portfolio(start) => {
                (Stage::Plan, Some(start.targets), start.clearing, vec![])
            }
            ExecutionMode::Direct(specs) => (
                Stage::Direct,
                None,
                false,
                direct::prepare(book, specs, parallel)?,
            ),
        };
        let owner = book.ticket();
        // 票号仅在某个常驻账本中唯一，同名执行也不能跨账户借用交易端口。
        use std::sync::atomic::{AtomicU64, Ordering};
        static GENERATION: AtomicU64 = AtomicU64::new(1);
        let generation = GENERATION.fetch_add(1, Ordering::Relaxed);
        book.session.execution.command_owner = Some(generation);
        Ok(Driver {
            generation,
            owner,
            run: execution.into(),
            stage,
            direct,
            jobs: vec![],
            retained: Default::default(),
            handoff: false,
            pending: None,
            deadline,
            parallel,
            clearing,
            prechecked,
            replan: false,
            reduced: false,
            subscribed: None,
            subscription_dirty: false,
            interrupts: Vec::new(),
            targets,
            evidence: HashMap::new(),
            rejections: vec![],
            refresh_error: None,
            stop: None,
            shutdown: None,
            sweep: None,
            control,
            dispatching: HashMap::new(),
            quota_deadline: None,
            quota_watch: false,
            quota_waits: Default::default(),
        })
    }

    fn require_owner(&self, book: &Resident, run: &str) -> LedgerResult<()> {
        if book.session.execution.command_owner != Some(self.generation) {
            return Err(runtime("账户执行已切换"));
        }
        self.require(run)
    }
    fn require(&self, run: &str) -> LedgerResult<()> {
        if self.run != run {
            return Err(runtime("账户执行已切换"));
        }
        Ok(())
    }
    /// 已受理的本轮定量依据，保留重定价时的实际起始净仓。
    pub fn planned_position(&self, symbol: &str) -> Option<(f64, f64)> {
        if self.stop.is_some() {
            return None;
        }
        let size = self.evidence.get(symbol)?.sizing.as_ref()?;
        Some((size.values.3?, size.values.2?))
    }
    /// 定量完成且未启动执行腿时，账户可把未变化的目标留给同合约增强实例。
    pub fn base_target(&self, symbol: &str) -> Option<(f64, Option<(f64, f64)>)> {
        let job = self.jobs.iter().find(|j| j.instance.symbol == symbol)?;
        if self.clearing
            || job.instance.rules.clear
            || job.reduction.is_some()
            || job.instance.option
        {
            return None;
        }
        let sides = job.instance.rules.side_targets;
        let target = match sides {
            Some((long, short)) => long - short,
            None => self.evidence.get(symbol)?.sizing.as_ref()?.values.2?,
        };
        Some((target, sides))
    }

    pub fn retain_base(&mut self, book: &Resident, symbol: &str) -> LedgerResult<()> {
        let (target, _) = self
            .base_target(symbol)
            .ok_or_else(|| invalid("缺少增强基准目标"))?;
        self.retained
            .insert(symbol.into(), (book.net(symbol)?, target));
        self.jobs.retain(|j| j.instance.symbol != symbol);
        Ok(())
    }

    /// 先撤回原插件权限，再把指定合约交还原有撤单、补查成交与重新定量流程。
    /// 首次交接返回 true，撤单后重新定量的同一合约不再重复扫描。
    pub fn reclaim(&mut self, book: &mut Resident, symbol: &str) -> bool {
        if !book.session.execution.reclaim.insert(symbol.into()) {
            return false;
        }
        self.prechecked = false;
        self.sweep = None;
        self.handoff = true;
        self.stage = Stage::Sweep;
        true
    }

    pub fn can_accept_base(&self, symbol: &str) -> bool {
        !self.clearing
            && self.stop.is_none()
            && self.jobs.iter().any(|j| {
                j.instance.symbol == symbol
                    && !j.instance.option
                    && j.reduction.is_none()
                    && j.instance.error.is_none()
            })
    }

    pub fn defer_base(&mut self, symbol: &str, reason: &str) {
        if let Some(i) = self.jobs.iter().position(|j| j.instance.symbol == symbol) {
            let target = self.base_target(symbol).map(|t| t.0);
            self.jobs.remove(i);
            self.rejections.push((
                symbol.into(),
                target,
                "COMMON.TARGET.PREEMPTED".into(),
                reason.into(),
                true,
            ));
        }
    }

    pub fn respond(
        &mut self,
        book: &mut Resident,
        risk: &mut Risk,
        run: &str,
        cmd: &Command,
        reply: Reply,
        now: f64,
    ) -> LedgerResult<()> {
        self.require_owner(book, run)?;
        self.discard_operation(risk, cmd.ticket, 0);
        if cmd.leg == 0 {
            if self.pending != Some(cmd.ticket) {
                return Err(runtime("失效的账户操作回执"));
            }
            self.pending = None;
            if self.stop.is_some() && !matches!(&cmd.action, Action::Cleanup(..) | Action::Stop(..))
            {
                return Ok(());
            }
            return self.complete(book, &cmd.action, reply);
        }
        let job = self.instance_mut(cmd.leg)?;
        if job.pending != Some(cmd.ticket) {
            return Err(runtime("失效的品种操作回执"));
        }
        job.pending = None;
        job.complete(book, &cmd.action, reply, now)?;
        Ok(())
    }
    pub fn strategy_finished(
        &mut self,
        run: &str,
        leg: u64,
        failure: Option<Failure>,
    ) -> LedgerResult<()> {
        self.require(run)?;
        let instance = self.instance_mut(leg)?;
        instance.orders.returned = true;
        instance.orders.waits.clear();
        let pending = instance.pending.is_some();
        if let Some(f) = failure {
            if instance.orders.retiring() {
                if let Some(r) = self
                    .jobs
                    .iter_mut()
                    .find(|j| j.instance.orders.id == leg)
                    .and_then(|j| j.reduction.as_mut())
                {
                    r.previous_failure = Some(f);
                }
            } else {
                instance.error.get_or_insert(f);
            }
        }
        self.quota_watch |= pending;
        Ok(())
    }
    pub fn stop_engine(&mut self, run: &str, cancel: bool) -> LedgerResult<()> {
        self.require(run)?;
        self.stop.get_or_insert(cancel);
        Ok(())
    }

    fn withdrawn(&self, book: &Resident, cmd: &Command) -> LedgerResult<bool> {
        if cmd.leg == 0 {
            return Ok(false);
        }
        let orders = &self.instance(cmd.leg)?.orders;
        let key = match &cmd.action {
            Action::Cancel(k, _) | Action::Reconcile(k) | Action::Trades(k) => Some(k),
            _ => None,
        };
        Ok(orders.preempted() && !orders.cleaning(book, key))
    }
    /// 报撤进入额度队列、重新获准和实际发送共用同一份意图。已终态的撤单无需再发。
    fn check_command(
        &self,
        book: &Resident,
        leg: u64,
        ticket: u64,
        now: f64,
        cancel: Option<&Key>,
        place_wait: Option<f64>,
    ) -> Result<bool, Failure> {
        let limit = self.deadline.unwrap_or(f64::INFINITY);
        if let Some(key) = cancel {
            if book.session.is_terminal(key) {
                return Ok(false);
            }
            if leg == 0 && self.pending == Some(ticket) && self.stop.is_none() {
                return Self::budget(limit, now).map(|_| true);
            }
        }
        let job = self.instance(leg)?;
        let op = job
            .orders
            .operations
            .front()
            .filter(|op| op.result.is_none());
        let Some(op) = op.filter(|_| job.pending == Some(ticket) && self.stop.is_none()) else {
            return Err(Failure::blocked(
                "COMMON.EXECUTION.CANCELLED",
                "发送意图已失效",
            ));
        };
        if (job.orders.preempted() && !job.orders.cleaning(book, cancel))
            || (cancel.is_none() && (job.orders.returned || job.orders.retiring()))
        {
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
}
