use super::*;

#[derive(Default)]
pub struct Sweep {
    keys: VecDeque<Key>,
    cancel_sent: bool,
    checked: bool,
    repaired: bool,
    issue: Option<Failure>,
    unresolved: Vec<(Key, Failure)>,
}

impl Sweep {
    pub fn begin(book: &mut Resident) -> LedgerResult<Sweep> {
        let run = &book.session.execution;
        if run.command_owner.is_some() || !run.cancelling.is_empty() {
            return Err(runtime("账户已有执行或撤单核对进行中"));
        }
        Ok(Sweep::new(book))
    }

    fn new(book: &mut Resident) -> Self {
        Self {
            keys: book.begin_cancel().into(),
            ..Self::default()
        }
    }

    pub fn respond(&mut self, failure: Option<Failure>) {
        if let Some(error) = failure {
            self.issue = Some(error);
        }
    }

    // 每次外部操作后重新读当前回报。撤单请求的成功或失败都不能代替真实终态。
    pub fn next(&mut self, book: &Resident, stop_on_error: bool) -> Option<Action> {
        while let Some(key) = self.keys.front().cloned() {
            let order = book.session.get(&key);
            let terminal = order.as_ref().is_some_and(|o| o.terminal());
            if !terminal && !self.cancel_sent {
                self.cancel_sent = true;
                return Some(Action::Cancel(key, false));
            }
            let gap = order.as_ref().and_then(|o| o.gap());
            if !self.checked && (!terminal || gap == Some(Gap::Report)) {
                self.checked = true;
                return Some(Action::Reconcile(key));
            }
            if terminal && !self.repaired && gap == Some(Gap::Trades) {
                self.repaired = true;
                return Some(Action::Trades(key));
            }
            if !terminal {
                let issue = self.issue.take().unwrap_or_else(|| {
                    Failure::blocked(
                        "COMMON.ORDER.TERMINAL_UNCONFIRMED",
                        format!("旧委托 {} 终态尚未确认", key.1),
                    )
                });
                self.unresolved.push((key, issue));
                if stop_on_error {
                    return None;
                }
            }
            self.keys.pop_front();
            self.cancel_sent = false;
            self.checked = false;
            self.repaired = false;
            self.issue = None;
        }
        None
    }

    pub fn pending(&self, book: &Resident) -> Option<(bool, String)> {
        let mut restricted = true;
        let mut details = Vec::new();
        for (key, failure) in &self.unresolved {
            if !book.session.is_terminal(key) {
                restricted &= failure.code == "COMMON.CANCEL.RESTRICTED";
                details.push(format!("{}:{} {}", key.0, key.1, failure.message));
            }
        }
        (!details.is_empty()).then(|| (restricted, details.join("; ")))
    }
}

impl Driver {
    fn load_plans(
        &mut self,
        plans: Vec<(Plan, f64, crate::sizing::PlanPosition)>,
        mut rejected: Vec<Rejection>,
        opening: bool,
    ) -> LedgerResult<()> {
        if !opening {
            self.jobs.clear();
            self.retained.clear();
            self.rejections = std::mem::take(&mut rejected);
        }
        for (
            Plan {
                symbol,
                rules,
                option,
                ..
            },
            target,
            position,
        ) in plans
        {
            if !target.is_finite() {
                return Err(invalid("执行目标无效"));
            }
            if opening {
                let job = self
                    .jobs
                    .iter_mut()
                    .find(|j| j.instance.symbol == symbol && j.queue == Queue::Open)
                    .ok_or_else(|| invalid("重算结果不属于待开仓任务"))?;
                // 权益变化只更新本轮尚未执行的开仓目标，整轮成交基准不重置。
                let current = position.net();
                if rules.side_targets.map_or_else(
                    || !rules.managed() && current * (target - current) < 0.,
                    |(l, s)| l + 1e-9 < position.long || s + 1e-9 < position.short,
                ) {
                    job.fail(Failure::blocked(
                        "COMMON.POSITION.CHANGED",
                        "重算后不再是增仓方向",
                    ));
                    continue;
                }
                job.opening = Some(target);
                job.instance.rules = rules;
                if job.instance.rules.side_targets.is_none()
                    && same(current, target)
                    && !job.instance.rules.managed()
                {
                    job.queue = Queue::Finished;
                    job.opening = None;
                    job.target.plan.begin_phase(target);
                }
                continue;
            }
            let mut job = Job {
                target: TargetExecution::default(),
                instance: TradingInstance::new(symbol, rules, TradingPermission::Target, option),
                queue: Queue::Finished,
                opening: None,
                reduction: None,
            };
            if let Some(request) = &self.targets()?.reduction {
                // 单合约请求不经过组合清零、净仓分腿或全账户撤单。
                if job.instance.option
                    || job.instance.rules.clear
                    || job.instance.symbol != request.symbol
                {
                    return Err(invalid("减仓请求与执行计划冲突"));
                }
                job.target.plan.baseline = Some(position.net());
                let held = match request.side {
                    PositionSide::Long => position.long,
                    PositionSide::Short => position.short,
                };
                job.protect(request.clone(), held);
                self.jobs.push(job);
                continue;
            }
            let dispatch = if let Some(goal) = job.instance.rules.side_targets {
                Ok(job.target.plan.dispatch_sides(&position, goal))
            } else {
                job.target.plan.dispatch(
                    &job.instance.symbol,
                    target,
                    position,
                    job.instance.rules.clear
                        && (job.instance.rules.dual || job.instance.rules.offset),
                )
            };
            match dispatch {
                Ok((reduction, open, noop)) => {
                    if option {
                        job.opening = Some(target);
                        if target > 0. {
                            job.queue = Queue::Open;
                        }
                    } else if !noop {
                        if open {
                            job.opening = Some(target);
                        }
                        job.queue = if reduction.is_some() {
                            Queue::Reduce(open)
                        } else {
                            Queue::Open
                        };
                    }
                }
                Err(error) => job.fail(error.into()),
            }
            self.jobs.push(job);
        }
        for (symbol, _, code, message, blocked) in rejected {
            let job = self
                .jobs
                .iter_mut()
                .find(|j| j.instance.symbol == symbol && j.queue == Queue::Open)
                .ok_or_else(|| invalid("开仓重算拒绝不属于待开仓任务"))?;
            // 保留平仓阶段生成的整轮订单与成交证据。
            job.fail(Failure {
                code,
                message,
                blocked,
                retry_after: None,
            });
        }
        Ok(())
    }

    fn block(&mut self, reason: Failure) {
        for j in &mut self.jobs {
            if j.queue != Queue::Finished {
                j.fail(reason.clone());
            }
        }
    }

    fn fail_sweep(&mut self, error: Failure) {
        self.block(error.clone());
        self.refresh_error = Some(error);
        self.stage = Stage::Finish;
    }

    fn sweep(&mut self, book: &mut Resident, batch: &mut Batch) -> LedgerResult<()> {
        if self.prechecked {
            self.issue(book, Action::CheckOrders, batch);
            return Ok(());
        }
        let Some(sweep) = self.sweep.as_mut() else {
            self.issue(book, Action::QueryOrders, batch);
            return Ok(());
        };
        if let Some(action) = sweep.next(book, true) {
            self.issue(book, action, batch);
        } else if let Some((_, error)) = sweep.unresolved.pop() {
            self.fail_sweep(error);
        } else {
            self.stage = Stage::AfterSweep;
        }
        Ok(())
    }

    pub(super) fn complete(
        &mut self,
        book: &mut Resident,
        action: &Action,
        reply: Reply,
    ) -> LedgerResult<()> {
        match action {
            Action::Plan(candidates) => {
                let opening = self.stage == Stage::Reprice;
                let reduction = self.targets()?.reduction.is_some();
                let plans = reply.plans.ok_or_else(|| invalid("缺少目标换算结果"))?;
                let mut inputs: std::collections::HashMap<_, _> =
                    candidates.iter().map(|c| (&c.0, c)).collect();
                let mut rejected = reply.rejections;
                for (symbol, ..) in &rejected {
                    self.evidence.entry(symbol.clone()).or_default().sizing = None;
                }
                for (symbol, _, _, closed) in candidates {
                    if *closed {
                        rejected.push((
                            symbol.clone(),
                            None,
                            results::CLOSED.into(),
                            crate::conclusion::CLOSED_MESSAGE.into(),
                            true,
                        ));
                    }
                }
                for (s, ..) in &rejected {
                    inputs
                        .remove(s)
                        .ok_or_else(|| invalid("拒绝品种不属于本阶段"))?;
                }
                let planning = book.planning(inputs.keys().map(|&symbol| symbol.as_str()));
                let mut sized = Vec::with_capacity(plans.len());
                for mut plan in plans {
                    let (_, weight, risk, ..) = inputs
                        .remove(&plan.symbol)
                        .ok_or_else(|| invalid("换算品种不属于本阶段"))?;
                    let rules = &mut plan.rules;
                    rules.clear = self.clearing || *risk;
                    let position = planning.position(&plan.symbol, !opening && rules.managed())?;
                    let sizing = if let Some(weights) = self.targets()?.sides(&plan.symbol) {
                        if !rules.dual {
                            return Err(invalid("双向目标要求支持持仓方向的账户"));
                        }
                        let [long, short] =
                            position.size_sides(&plan.symbol, weights, &plan.pricing)?;
                        rules.side_targets = long.values.2.zip(short.values.2);
                        if short.values.2.is_none() {
                            short
                        } else {
                            long
                        }
                    } else {
                        position.size_target(&plan.symbol, *weight, &plan.pricing)?
                    };
                    let evidence = sizing.values;
                    // 后续阶段可重定价并覆盖最终换算凭证，保留当轮实际使用的输入。
                    let (equity, unrounded, quantity, current, step, _, _, _, reason) = evidence;
                    let (
                        kind,
                        mode,
                        price,
                        multiplier,
                        _,
                        precision,
                        _,
                        min_notional,
                        native_price,
                    ) = &plan.pricing;
                    // @trace 已计算本次目标数量
                    trace!(
                        plan.symbol,
                        opening,
                        kind,
                        mode,
                        weight,
                        equity,
                        price,
                        multiplier,
                        current,
                        unrounded,
                        quantity,
                        step,
                        precision,
                        sizing.minimum,
                        native_price,
                        min_notional,
                        reason,
                    );
                    // 重定价替换本轮数量依据，已准备过的策略仍用于解释减仓结果。
                    let record = self.evidence.entry(plan.symbol.clone()).or_default();
                    record.strategy = true;
                    record.sizing = (rules.side_targets.is_none() && !reduction).then_some(sizing);
                    let quantity = rules.side_targets.map(|(l, s)| l - s).or(quantity);
                    let Some(target) = quantity else {
                        rejected.push((
                            plan.symbol,
                            None,
                            reason.to_string(),
                            "目标数量不符合交易条件".to_owned(),
                            plan.pricing.1 == "quantity",
                        ));
                        continue;
                    };
                    rules.stock = plan.pricing.0 == "stock";
                    if rules.stock && (target < 0. || position.net() < 0.) {
                        rejected.push((
                            plan.symbol,
                            Some(target),
                            "COMMON.POSITION.UNCONFIRMED".into(),
                            "股票多头账户不能持有或建立空仓".into(),
                            true,
                        ));
                        continue;
                    }
                    rules.step = if rules.offset || rules.stock {
                        Some(1.)
                    } else if rules.side_targets.is_some() {
                        plan.pricing.4.or(step)
                    } else {
                        step
                    };
                    rules.min_quantity = if rules.offset {
                        Default::default()
                    } else {
                        plan.pricing.6
                    };
                    // 审计证据会折算计价币，发送校验必须与委托价格使用同一原币。
                    rules.min_notional = plan.pricing.7.unwrap_or(0.);
                    sized.push((plan, target, position));
                }
                if !inputs.is_empty() {
                    return Err(invalid("换算结果缺少本阶段品种"));
                }
                self.load_plans(sized, rejected, opening)?;
                if opening {
                    self.stage = Stage::Open;
                } else if self.replan || reduction {
                    self.stage = Stage::Reduce;
                } else {
                    let dispatch =
                        self.clearing || self.jobs.iter().any(|j| j.queue != Queue::Finished);
                    let eligible = dispatch
                        || (self.rejections.is_empty()
                            && self.jobs.iter().all(|j| j.instance.error.is_none()));
                    self.stage = if eligible
                        && (dispatch || self.prechecked || !book.session.portfolio_idle())
                    {
                        Stage::Sweep
                    } else {
                        Stage::AfterSweep
                    };
                }
            }
            Action::CheckOrders => self.stage = Stage::AfterSweep,
            Action::QueryOrders => {
                if let Some(failure) = reply.failure {
                    self.block(failure.clone());
                    self.refresh_error = Some(failure);
                    self.stage = Stage::Finish;
                    return Ok(());
                }
                self.sweep = Some(Sweep::new(book));
            }
            Action::Cancel(..) | Action::Reconcile(_) | Action::Trades(_) => {
                self.sweep.as_mut().unwrap().respond(reply.failure);
            }
            Action::Subscribe(_) => {
                if let Some(error) = reply.failure {
                    for direct in &mut self.direct {
                        direct.instance.error = Some(error.clone());
                    }
                    self.fail_sweep(error);
                }
            }
            Action::RefreshCash if self.stage == Stage::AfterSweep => {
                if let Some(error) = reply.failure {
                    self.fail_sweep(error);
                } else {
                    self.replan = true;
                    self.stage = Stage::Replan;
                }
            }
            Action::RefreshCash => {
                self.refresh_error = reply.failure;
                self.stage = Stage::Settle;
            }
            Action::Cleanup(which) => self.shutdown.as_mut().unwrap().complete(book, which, reply),
            Action::Stop(..) => self.stage = Stage::Finish,
            _ => return Err(invalid("未知账户操作")),
        }
        Ok(())
    }

    fn settle(&mut self, book: &mut Resident) {
        if !self.jobs.iter().any(|j| j.queue == Queue::Open) {
            self.stage = Stage::Finish;
            return;
        }
        self.open(book)
    }

    fn settle_cancel(&self, book: &mut Resident) -> LedgerResult<bool> {
        let mut deltas = HashMap::<String, f64>::new();
        for ((symbol, _), delta) in book.cancel_deltas() {
            *deltas.entry(symbol).or_default() += delta;
        }
        for (symbol, delta) in &deltas {
            let before = match self
                .jobs
                .iter()
                .find(|job| job.instance.symbol == *symbol)
                .and_then(|job| job.target.plan.baseline)
            {
                Some(baseline) => baseline,
                None => book
                    .session
                    .basis
                    .as_ref()
                    .ok_or_else(|| runtime("缺少撤单前持仓"))?
                    .net(symbol),
            };
            if !same(book.position_quantities(symbol)?.0, before + delta) {
                return Err(runtime("撤单期间成交尚未反映到持仓"));
            }
        }
        Ok(!deltas.is_empty())
    }
    fn ready_for_opening(&self, book: &Resident) -> bool {
        book.interruption().is_none()
            && book.session.portfolio_idle()
            && book.account.readable(None)
            && book.session.basis.as_ref().is_some_and(|b| !b.degraded)
            && self.jobs.iter().all(|job| {
                let task = &job.target.plan;
                let symbol = &job.instance.symbol;
                task.goal().is_none_or(|goal| {
                    book.position_quantities(symbol)
                        .is_ok_and(|p| same(p.0, goal) && task.sides_reached(p))
                })
            })
            && book.execution_orders().iter().all(|(symbol, rows)| {
                book.settlement(
                    symbol,
                    self.jobs
                        .iter()
                        .find(|j| j.instance.symbol == *symbol)
                        .map(|j| &j.target.plan),
                    rows,
                    false,
                )
                .1
                 .1 == Some(true)
            })
            && book.unknown.is_empty()
            && !book.blocked()
            && book
                .session
                .execution
                .reservations
                .values()
                .all(|r| r.managed.is_some())
    }
    fn open(&mut self, book: &Resident) {
        // 未能定量的持仓不会创建减仓任务。除按交易时段隔离的品种外，不能假定它无需减仓。
        let unplanned = self.rejections.iter().any(|(symbol, _, code, ..)| {
            code != results::CLOSED
                && code != "COMMON.TARGET.PREEMPTED"
                && !book
                    .position_quantities(symbol)
                    .is_ok_and(|p| p.1 == 0. && p.2 == 0.)
        });
        let failed = self
            .jobs
            .iter()
            .any(|j| j.instance.error.is_some() || j.instance.resting);
        if unplanned || failed || self.refresh_error.is_some() || !self.ready_for_opening(book) {
            // @trace $开仓检查
            trace!(
                unplanned,
                failed,
                refresh_error = self.refresh_error.as_ref().map(|e| &e.code)
            );
            self.block(Failure::blocked(
                "COMMON.POSITION.UNCONFIRMED",
                "减仓未完成或持仓尚未核清，已阻断后续开仓",
            ));
            self.stage = Stage::Finish;
        } else {
            self.stage = if self.reduced {
                Stage::Reprice
            } else {
                Stage::Open
            };
        }
    }

    pub fn has_subscription(&self) -> bool {
        self.subscribed.is_some()
    }

    fn drive_jobs(
        &mut self,
        book: &mut Resident,
        now: f64,
        batch: &mut Batch,
    ) -> LedgerResult<bool> {
        if self.subscribed != Some(self.stage) || self.subscription_dirty {
            self.subscription_dirty = false;
            let symbols: Vec<_> = self
                .jobs
                .iter()
                .filter(|j| j.run(self.stage))
                .map(|j| j.instance.symbol.clone())
                .collect();
            if symbols.is_empty() {
                return Ok(false);
            }
            self.subscribed = Some(self.stage);
            self.issue(book, Action::Subscribe(symbols), batch);
            return Ok(true);
        }
        let active = self
            .jobs
            .iter()
            .filter(|j| j.run(self.stage) && j.instance.orders.id != 0)
            .count();
        let mut capacity = self.parallel.saturating_sub(active);
        for job in &mut self.jobs {
            if !job.run(self.stage) {
                continue;
            }
            if self.stage == Stage::Reduce {
                self.reduced = true;
            }
            if job.instance.pending.is_some() {
                job.instance.resolve_waits(book, now, batch);
                continue;
            }
            if job.instance.orders.id == 0 {
                if capacity == 0 {
                    continue;
                }
                if let Err(err) = job.begin(book) {
                    job.fail(err.into());
                    continue;
                }
                if !job.run(self.stage) {
                    continue;
                }
                if job.launch(book, now, batch) {
                    capacity -= 1;
                }
                continue;
            }
            if job.instance.progress(book, now, batch, Some(&job.target))? {
                // 算法返回、在途回执和撤单核对都完成，旧腿此时才可释放。
                if job.instance.orders.retiring && job.instance.error.is_none() {
                    job.instance.orders = OrderSession::default();
                    if active > self.parallel {
                        // 旧留单核清不占用新的算法槽，待有空位时再启动。
                        batch.by(now);
                        continue;
                    }
                    if let Err(e) = job.begin_reduction(book) {
                        job.fail(e.into());
                    } else if job.queue == Queue::Protect && job.launch(book, now, batch) {
                        continue;
                    }
                }
                let next_leg = if job.instance.error.is_some()
                    || job.instance.resting
                    || job.reduction.is_some()
                {
                    false
                } else if job.instance.rules.managed() || job.instance.rules.side_targets.is_some()
                {
                    match job
                        .target
                        .plan
                        .futures_step(book, &job.instance.symbol, true)
                    {
                        Ok(next) => next,
                        Err(e) => {
                            job.fail(e.into());
                            false
                        }
                    }
                } else {
                    job.instance.rules.dual
                        && job.instance.rules.clear
                        && job.target.leg.buy
                        && book
                            .position_quantities(&job.instance.symbol)
                            .is_ok_and(|p| p.2 == 0. && p.1 > 0.)
                };
                if next_leg && job.launch(book, now, batch) {
                    continue;
                }
                capacity += 1;
                if !job.instance.resting {
                    job.instance.orders.id = 0;
                }
                job.queue = match job.queue {
                    Queue::Reduce(true) => Queue::Open,
                    _ => Queue::Finished,
                };
            }
        }
        if capacity > 0
            && self
                .jobs
                .iter()
                .any(|j| j.run(self.stage) && j.instance.orders.id == 0)
        {
            batch.by(now);
        }
        Ok(self.jobs.iter().any(|j| j.run(self.stage)))
    }

    pub(super) fn step(&mut self, book: &mut Resident, now: f64) -> LedgerResult<Batch> {
        let mut batch = Batch {
            interrupts: std::mem::take(&mut self.interrupts),
            ..Default::default()
        };
        if book.interruption().is_some() || self.deadline.is_some_and(|t| now >= t) {
            self.stop.get_or_insert(false);
        }
        if self.stop.is_some() && self.stage != Stage::Finish {
            self.stage = Stage::Stopping;
        } else if let Some(d) = self.deadline {
            batch.by(d);
        }
        while self.pending.is_none() {
            match self.stage {
                Stage::Direct => {
                    if self.drive_direct(book, now, &mut batch)? {
                        break;
                    }
                    self.stage = Stage::Refresh;
                }
                Stage::Plan | Stage::Replan | Stage::Reprice => self.plan(book, &mut batch)?,
                Stage::Sweep => self.sweep(book, &mut batch)?,
                Stage::AfterSweep => {
                    if std::mem::take(&mut self.handoff) {
                        // 交接前最后一笔可能在定量后、开始撤单前成交，必须重新获取实际仓位。
                        book.cancel_deltas();
                        self.issue(book, Action::RefreshCash, &mut batch);
                    } else if self.settle_cancel(book)? {
                        // 撤单期间有成交，重新定量前先核对整户资金和持仓。
                        self.issue(book, Action::RefreshCash, &mut batch);
                    } else {
                        self.stage = Stage::Reduce;
                    }
                }
                Stage::Reduce | Stage::Open => {
                    if self.drive_jobs(book, now, &mut batch)? {
                        break;
                    }
                    self.stage = if self.stage == Stage::Reduce && !self.reduced {
                        Stage::Settle
                    } else {
                        Stage::Refresh
                    };
                }
                Stage::Refresh => {
                    if let Some(issue) = book.settlement_issue() {
                        // @trace 结算尚未确认，未发起资金刷新
                        trace!(issue.code);
                        self.refresh_error = Some(issue);
                        self.stage = Stage::Settle;
                    } else {
                        self.issue(book, Action::RefreshCash, &mut batch);
                    }
                }
                Stage::Settle => self.settle(book),
                Stage::Stopping => {
                    if self.instances().any(|i| i.pending.is_some()) {
                        break;
                    }
                    let command = if self.stop == Some(true) && book.interruption().is_none() {
                        if self.shutdown.is_none() {
                            self.shutdown = Some(stop::Shutdown::new(self.instances(), book));
                        }
                        self.shutdown.as_mut().unwrap().next(book)
                    } else if let Some(shutdown) = self.shutdown.as_mut() {
                        shutdown.finish(book)
                    } else {
                        Action::Stop(false, vec![])
                    };
                    self.issue(book, command, &mut batch);
                }
                Stage::Finish => {
                    batch.finished = true;
                    break;
                }
            }
        }
        Ok(batch)
    }
}

impl Job {
    fn begin(&mut self, book: &mut Resident) -> LedgerResult<()> {
        if self.queue == Queue::Protect {
            return self.begin_reduction(book);
        }
        let symbol = &self.instance.symbol;
        let target = if self.queue == Queue::Open {
            self.opening.take()
        } else {
            self.target.plan.target()
        }
        .ok_or_else(|| runtime("缺少阶段目标"))?;
        if self.instance.rules.managed() || self.instance.rules.side_targets.is_some() {
            if let Some(goal) = self.instance.rules.side_targets {
                self.target
                    .plan
                    .start_sides(book, symbol, goal, self.queue == Queue::Open)?;
            } else {
                self.target
                    .plan
                    .start_futures(book, symbol, target, self.instance.rules.clear)?;
            }
            if !self.target.plan.futures_step(book, symbol, false)? {
                self.queue = Queue::Finished;
            }
        } else if matches!(self.queue, Queue::Reduce(_))
            && !(self.instance.rules.dual && self.instance.rules.clear)
        {
            match self.target.plan.reduction(book, symbol, target)? {
                "send" => {}
                "done" => {
                    self.queue = if self.queue == Queue::Reduce(true) {
                        Queue::Open
                    } else {
                        Queue::Finished
                    }
                }
                "frozen" => self.fail(Failure::blocked(
                    "COMMON.NO_AVAILABLE_POSITION",
                    "当前可平数量为 0，跳过平仓",
                )),
                _ => self.fail(Failure::blocked(
                    "COMMON.POSITION.CHANGED",
                    "撤单后持仓已变化，原减仓任务不再适用",
                )),
            }
        } else {
            self.target.plan.begin_phase(target);
        }
        Ok(())
    }

    fn launch(&mut self, book: &mut Resident, now: f64, batch: &mut Batch) -> bool {
        // 新腿不可执行时仍需处理同批其他品种的委托、成交和持久化命令。
        let (start, long, short, ..) = match book.position_quantities(&self.instance.symbol) {
            Ok(p) => p,
            Err(e) => {
                self.fail(e.into());
                return false;
            }
        };
        let id = book.ticket();
        if let Some(reduction) = self.reduction.as_mut() {
            reduction.closing_leg = Some(id);
            self.instance.permission = TradingPermission::ReduceOnly(reduction.request.side);
            self.instance.request_id = Some(reduction.request.id.clone());
        }
        let close_short = self.instance.rules.side_targets.is_none()
            && self.instance.rules.dual
            && self.instance.rules.clear
            && short > 0.;
        let target = if close_short {
            long
        } else {
            self.target.plan.target().unwrap()
        };
        self.instance.orders = OrderSession {
            id,
            ..Default::default()
        };
        self.target.leg = Leg {
            start,
            started: now,
            buy: target > start,
            side_goal: close_short.then_some(long),
            ..Default::default()
        };
        batch.commands.push(Command {
            ticket: id,
            leg: id,
            symbol: self.instance.symbol.clone(),
            action: Action::Launch,
        });
        true
    }
}
