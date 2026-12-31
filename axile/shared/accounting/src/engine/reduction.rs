//! 同一驱动内移交合约。请求只冻结旧腿，核清前不能计算新腿的下单量。
use super::*;

#[derive(Clone, Debug, PartialEq)]
pub struct ExecutionRequest {
    pub id: String,
    pub symbol: String,
    pub side: PositionSide,
    /// None 表示核清后的该方向全部仓位，Some 是本次最多允许减少的数量。
    pub quantity: Option<f64>,
}

impl ExecutionRequest {
    fn validate(&self) -> LedgerResult<()> {
        if self.id.trim().is_empty()
            || self.symbol.trim().is_empty()
            || self.quantity.is_some_and(|v| !v.is_finite() || v <= 0.)
        {
            return Err(invalid("减仓请求缺少有效身份、合约或数量"));
        }
        Ok(())
    }
    // 撤旧平仓单时的新增成交抵扣指定数量。全平则包括撤旧开仓单时的新增成交。
    fn remaining(&self, trigger: f64, held: f64) -> f64 {
        self.quantity.map_or(held, |cap| {
            let floor = (trigger - cap).max(0.);
            (held - floor).clamp(0., cap)
        })
    }

    fn held(&self, book: &Resident) -> LedgerResult<f64> {
        let (_, long, short, ..) = book.position_quantities(&self.symbol)?;
        Ok(match self.side {
            PositionSide::Long => long,
            PositionSide::Short => short,
        })
    }
}

/// 原调仓目标和接管时的持仓分开记录，整轮结算仍用最初的 baseline。
pub struct Reduction {
    pub request: ExecutionRequest,
    pub original_target: Option<f64>,
    pub held_at_trigger: f64,
    pub held_at_handoff: Option<f64>,
    pub target_held: Option<f64>,
    pub previous_leg: Option<u64>,
    pub closing_leg: Option<u64>,
    pub previous_failure: Option<Failure>,
}

impl Start {
    /// 空闲账户只规划请求合约，保留交易范围和时间窗口，不做整户撤单或持仓补零。
    pub fn reduction(mut targets: Targets, request: ExecutionRequest) -> LedgerResult<Self> {
        request.validate()?;
        targets.scope_reduction(request)?;
        Ok(Self {
            targets,
            clearing: false,
        })
    }
}

impl Driver {
    /// 对已规划的合约动态发起减仓，包括尚未启动、无差额和已经留单的任务。
    /// true 表示首次受理，false 表示相同请求重投。调用方负责跨执行去重。
    pub fn request_reduction(
        &mut self,
        book: &Resident,
        run: &str,
        request: ExecutionRequest,
    ) -> LedgerResult<bool> {
        self.require_owner(book, run)?;
        request.validate()?;
        if let Some(old) = self.reductions().find(|r| r.request.id == request.id) {
            return if old.request == request {
                Ok(false)
            } else {
                Err(invalid("减仓请求身份冲突"))
            };
        }
        if self.clearing
            || self.stop.is_some()
            || book.interruption().is_some()
            || !matches!(self.stage, Stage::Reduce | Stage::Open)
        {
            return Err(runtime("本轮暂不能接管合约，请保留请求并核对执行状态"));
        }
        let i = self
            .jobs
            .iter()
            .position(|j| j.instance.symbol == request.symbol)
            .ok_or_else(|| invalid("合约未通过本轮规划，禁止绕过交易范围"))?;
        let job = &mut self.jobs[i];
        if job.reduction.is_some()
            || job.instance.option
            || job.instance.error.is_some()
            || job.instance.rules.clear
        {
            return Err(runtime("已有减仓请求或任务不可接管"));
        }
        let held_at_trigger = request.held(book)?;
        let may_open = job.instance.orders.id != 0
            && job.target.leg.buy == (request.side == PositionSide::Long);
        if !may_open && same(held_at_trigger, 0.) {
            return Err(invalid("该方向无仓位或在途任务"));
        }
        job.protect(request, held_at_trigger);
        if job.instance.orders.id == 0 {
            self.subscription_dirty = true;
        } else {
            job.instance
                .orders
                .retire(Retirement::Reduction, &mut self.interrupts);
            self.quota_watch = true;
        }
        // 同一并发上限下优先使用释放的槽，保持其余合约之间的顺序。
        self.jobs[..=i].rotate_right(1);
        Ok(true)
    }

    /// 仅中断原合约。保护组取得主单余量和退出权限，原执行腿收回未移交的普通挂单。
    pub fn preempt(&mut self, symbol: &str) {
        if self.clearing || self.stop.is_some() || self.stage == Stage::Stopping {
            return;
        }
        let instance = if let Some(job) = self.jobs.iter_mut().find(|j| j.instance.symbol == symbol)
        {
            // 重定价回执必须先匹配原开仓队列，定量完成后账户会重放接管记录。
            if self.stage == Stage::Reprice && self.pending.is_some() {
                return;
            }
            if job.instance.orders.id == 0 || !job.run(self.stage) {
                job.queue = Queue::Finished;
            }
            &mut job.instance
        } else if let Some(d) = self.direct.iter_mut().find(|d| d.instance.symbol == symbol) {
            &mut d.instance
        } else {
            return;
        };
        if instance.orders.preempted() {
            return;
        }
        instance.resting = false;
        instance.error.get_or_insert_with(|| {
            Failure::blocked(
                "COMMON.TARGET.PREEMPTED",
                format!("条件单已接管 {symbol}，原任务停止"),
            )
        });
        instance
            .orders
            .retire(Retirement::Protection, &mut self.interrupts);
        self.quota_watch = true;
    }

    // 原腿可能已结束或留单。只有仍在运行的清理过程可以让保护组等待。
    pub fn cleaning_order(&self, book: &Resident, key: &Key) -> bool {
        let Some(owner) = book.session.execution.owned.get(key) else {
            return false;
        };
        !owner.attached
            && self.jobs.iter().any(|j| {
                j.run(self.stage)
                    && j.instance.orders.id == owner.leg
                    && j.instance.orders.preempted()
            })
    }

    pub fn reductions(&self) -> impl Iterator<Item = &Reduction> {
        self.jobs.iter().filter_map(|j| j.reduction.as_ref())
    }
}

impl OrderSession {
    fn retire(&mut self, to: Retirement, interrupts: &mut Vec<u64>) {
        if self.id != 0 && !self.returned && !self.retiring() {
            interrupts.push(self.id);
        }
        self.retirement = to;
        if to == Retirement::Reduction {
            self.leave.retain(|_, state| *state != LeaveOrder::Retain);
        }
    }
}

impl Job {
    pub(super) fn protect(&mut self, request: ExecutionRequest, held_at_trigger: f64) {
        let previous_leg = (self.instance.orders.id != 0).then_some(self.instance.orders.id);
        self.reduction = Some(Reduction {
            original_target: self.opening.take().or_else(|| self.target.plan.goal()),
            request,
            held_at_trigger,
            held_at_handoff: None,
            target_held: None,
            previous_leg,
            closing_leg: None,
            previous_failure: None,
        });
        self.queue = Queue::Protect;
        self.instance.resting = false;
    }

    pub(super) fn begin_reduction(&mut self, book: &Resident) -> LedgerResult<()> {
        let r = self
            .reduction
            .as_mut()
            .ok_or_else(|| runtime("缺少减仓请求"))?;
        book.check_submission(&self.instance.symbol)?;
        if !book.session.complete
            || book.session.has_active(&self.instance.symbol)
            || book
                .session
                .execution
                .reservations
                .contains_key(&self.instance.symbol)
            || book.blocked()
            || book.interruption().is_some()
        {
            return Err(runtime("委托、成交或发送占用未核清，禁止启动减仓腿"));
        }
        let net = book.net(&self.instance.symbol)?;
        let held = r.request.held(book)?;
        let qty = r.request.remaining(r.held_at_trigger, held);
        let target = match r.request.side {
            PositionSide::Long => net - qty,
            PositionSide::Short => net + qty,
        };
        r.held_at_handoff = Some(held);
        r.target_held = Some(held - qty);
        self.target.plan.begin_phase(target);
        self.instance.rules.side_targets = None;
        if same(qty, 0.) {
            self.queue = Queue::Finished;
        }
        Ok(())
    }
}
