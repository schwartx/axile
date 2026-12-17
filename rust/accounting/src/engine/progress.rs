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

impl Resident {
    pub fn begin_sweep(&mut self) -> LedgerResult<Sweep> {
        let run = &self.session.execution;
        if run.driver.is_some() || !run.cancelling.is_empty() {
            return Err(runtime("账户已有执行或撤单核对进行中"));
        }
        Ok(Sweep::new(self))
    }
}

impl Sweep {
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

#[axile_trace::trace_impl(MAP_4)]
impl Driver {
    fn load_plans(
        &mut self,
        book: &mut Resident,
        plans: Vec<(Plan, f64, crate::sizing::PlanPosition)>,
        mut rejected: Vec<Rejection>,
        opening: bool,
    ) -> LedgerResult<()> {
        if !opening {
            self.jobs.clear();
            self.rejections = std::mem::take(&mut rejected);
            book.session.execution.symbols.clear();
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
                    .find(|j| j.symbol == symbol && j.queue == Queue::Open)
                    .ok_or_else(|| invalid("重算结果不属于待开仓任务"))?;
                // 权益变化只更新本轮尚未执行的开仓目标，整轮成交基准不重置。
                let current = position.net();
                if !job.rules.managed() && current * (target - current) < 0. {
                    job.fail(Failure::blocked(
                        "COMMON.POSITION.CHANGED",
                        "重算后不再是增仓方向",
                    ));
                    continue;
                }
                job.opening = Some(target);
                job.rules = rules;
                if same(current, target) && !job.rules.managed() {
                    job.queue = Queue::Finished;
                    job.opening = None;
                    book.begin_phase(&symbol, target);
                }
                continue;
            }
            if self.jobs.iter().any(|j| j.symbol == symbol) {
                return Err(invalid("重复品种任务"));
            }
            let mut job = Job {
                symbol: symbol.clone(),
                rules,
                option,
                queue: Queue::Finished,
                leg: Leg::default(),
                pending: None,
                error: None,
                resting: false,
                opening: None,
                persist_failed: false,
            };
            match book.dispatch(
                symbol.clone(),
                target,
                position,
                job.rules.clear && (job.rules.dual || job.rules.offset),
            ) {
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
                .find(|j| j.symbol == symbol && j.queue == Queue::Open)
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

    fn prepare(&mut self, book: &mut Resident) {
        let degraded = book.session.basis.as_ref().is_none_or(|b| b.degraded);
        let pending = book.resolve(degraded);
        if !pending.is_empty() {
            self.block(Failure::blocked(
                "COMMON.POSITION.UNCONFIRMED",
                "上一轮成交后的持仓尚待核对，已阻断本次下单",
            ));
            self.unresolved = pending;
            self.stage = Stage::Finish;
        } else {
            self.stage = Stage::Reduce;
        }
    }

    fn block_review(&mut self, error: Failure) {
        self.block(error.clone());
        self.refresh_error = Some(error);
        self.stage = Stage::Finish;
    }

    fn sweep(&mut self, book: &mut Resident, batch: &mut Batch) -> LedgerResult<()> {
        if self.prechecked && self.reviews.is_empty() {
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
            self.block_review(error);
        } else {
            self.stage = Stage::Review;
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
                let plans = reply.plans.ok_or_else(|| invalid("缺少目标换算结果"))?;
                let mut inputs: std::collections::HashMap<_, _> =
                    candidates.iter().map(|c| (&c.0, c)).collect();
                let mut rejected = reply.rejections;
                for (symbol, ..) in &rejected {
                    self.evidence.entry(symbol.clone()).or_default().sizing = None;
                }
                for (symbol, _, _, closed, _) in candidates {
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
                    let (_, weight, risk, closed, _) = inputs
                        .remove(&plan.symbol)
                        .ok_or_else(|| invalid("换算品种不属于本阶段"))?;
                    if *closed {
                        return Err(invalid("组合关闭的品种不能参与下单"));
                    }
                    let rules = &mut plan.rules;
                    rules.clear = self.clearing || *risk;
                    let position = planning.position(&plan.symbol, !opening && rules.managed())?;
                    let evidence = position.size_target(&plan.symbol, *weight, &plan.pricing)?;
                    let quantity = evidence.2;
                    let step = evidence.4;
                    let reason = evidence.8;
                    // 重定价替换本轮数量依据，已准备过的策略仍用于解释减仓结果。
                    let record = self.evidence.entry(plan.symbol.clone()).or_default();
                    record.strategy |= plan.session.is_none();
                    record.sizing =
                        Some(crate::sizing::Sizing::new(*weight, &plan.pricing, evidence));
                    if let Some((code, message)) = plan.session.take() {
                        rejected.push((plan.symbol, quantity, code, message, true));
                        continue;
                    }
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
                    rules.stock = plan.pricing.0 == "gm"
                        && [".SH", ".SZ", ".BJ"]
                            .iter()
                            .any(|s| plan.symbol.ends_with(s));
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
                    rules.protect &= rules.offset && !rules.clear;
                    rules.step = if rules.offset || rules.stock {
                        Some(1.)
                    } else {
                        step
                    };
                    rules.min_quantity = if rules.offset { None } else { plan.pricing.6 };
                    // 审计证据会折算计价币，发送校验必须与委托价格使用同一原币。
                    rules.min_notional = plan.pricing.7.unwrap_or(0.);
                    sized.push((plan, target, position));
                }
                if !inputs.is_empty() {
                    return Err(invalid("换算结果缺少本阶段品种"));
                }
                self.load_plans(book, sized, rejected, opening)?;
                if opening {
                    self.stage = Stage::Open;
                } else if self.replan {
                    self.prepare(book);
                } else {
                    let dispatch =
                        self.clearing || self.jobs.iter().any(|j| j.queue != Queue::Finished);
                    let eligible = dispatch
                        || (self.rejections.is_empty()
                            && self.jobs.iter().all(|j| j.error.is_none()));
                    self.stage = if !self.reviews.is_empty()
                        || (eligible && (dispatch || self.prechecked || !book.session.idle()))
                    {
                        Stage::Sweep
                    } else {
                        Stage::Review
                    };
                }
            }
            Action::CheckOrders => self.stage = Stage::Review,
            Action::QueryOrders => {
                if let Some(failure) = reply.failure {
                    self.block(failure.clone());
                    self.refresh_error = Some(failure);
                    self.stage = Stage::Finish;
                    return Ok(());
                }
                self.sweep = Some(Sweep::new(book));
            }
            Action::Reconcile(_) if self.stage == Stage::Review => {
                if let Some(error) = reply.failure {
                    self.block_review(error);
                }
            }
            Action::Cancel(..) | Action::Reconcile(_) | Action::Trades(_) => {
                self.sweep.as_mut().unwrap().respond(reply.failure);
            }
            Action::SaveTerminal(..) | Action::SaveReview(..) => {
                if let Some(error) = reply.failure {
                    self.block_review(error);
                } else if matches!(action, Action::SaveReview(..)) {
                    self.reviews.pop_front();
                    if self.reviews.is_empty() {
                        book.settle_cancel()?;
                        self.replan = true;
                        self.stage = Stage::Replan;
                    }
                }
            }
            Action::Subscribe(_) => self.subscribed = true,
            Action::RefreshCash => {
                self.refresh_error = reply.failure;
                self.stage = Stage::Settle;
            }
            Action::Cleanup(which, _) => {
                self.shutdown.as_mut().unwrap().complete(book, which, reply)
            }
            Action::Stop(..) => self.stage = Stage::Finish,
            _ => return Err(invalid("未知账户操作")),
        }
        Ok(())
    }

    fn settle(&mut self, book: &mut Resident) {
        book.finish_phase(self.refresh_error.is_some());
        if !self.jobs.iter().any(|j| j.queue == Queue::Open) {
            self.stage = Stage::Finish;
            return;
        }
        self.open(book)
    }

    fn open(&mut self, book: &Resident) {
        // 未能定量的持仓不会创建减仓任务。除按交易时段隔离的品种外，不能假定它无需减仓。
        let unplanned = self.rejections.iter().any(|(symbol, _, code, ..)| {
            code != results::CLOSED
                && !book
                    .position_quantities(symbol)
                    .is_ok_and(|p| p.1 == 0. && p.2 == 0.)
        });
        let failed = self.jobs.iter().any(|j| j.error.is_some() || j.resting);
        if unplanned || failed || self.refresh_error.is_some() || !book.ready_for_opening() {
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
        self.subscribed = false;
    }

    fn drive_jobs(
        &mut self,
        book: &mut Resident,
        now: f64,
        batch: &mut Batch,
    ) -> LedgerResult<bool> {
        if !self.subscribed {
            let symbols: Vec<_> = self
                .jobs
                .iter()
                .filter(|j| j.run(self.stage))
                .map(|j| j.symbol.clone())
                .collect();
            if symbols.is_empty() {
                return Ok(false);
            }
            self.issue(book, Action::Subscribe(symbols), batch);
            return Ok(true);
        }
        let active = self
            .jobs
            .iter()
            .filter(|j| j.run(self.stage) && j.leg.id != 0)
            .count();
        let mut capacity = self.parallel.saturating_sub(active);
        for job in &mut self.jobs {
            if !job.run(self.stage) {
                continue;
            }
            if self.stage == Stage::Reduce {
                self.reduced = true;
            }
            if job.pending.is_some() {
                job.resolve_waits(book, now, batch);
                continue;
            }
            if job.leg.id == 0 {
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
            if job.progress(book, now, self.persist, batch)? {
                if job.rules.managed() && job.error.is_none() && !job.resting {
                    match book.futures_step(&job.symbol, true) {
                        Ok(Some(_)) => {
                            job.launch(book, now, batch);
                            continue;
                        }
                        Err(e) => {
                            job.fail(e.into());
                            continue;
                        }
                        _ => {}
                    }
                }
                if job.rules.dual
                    && job.rules.clear
                    && job.error.is_none()
                    && !job.resting
                    && job.leg.buy
                    && book
                        .position_quantities(&job.symbol)
                        .is_ok_and(|p| p.2 == 0. && p.1 > 0.)
                {
                    job.launch(book, now, batch);
                    continue;
                }
                capacity += 1;
                job.leg.id = 0;
                job.queue = match job.queue {
                    Queue::Reduce(true) => Queue::Open,
                    _ => Queue::Finished,
                };
            }
        }
        if capacity > 0 && self.jobs.iter().any(|j| j.run(self.stage) && j.leg.id == 0) {
            batch.by(now);
        }
        Ok(self.jobs.iter().any(|j| j.run(self.stage)))
    }

    pub(super) fn advance(&mut self, book: &mut Resident, now: f64) -> LedgerResult<Batch> {
        let mut batch = Batch::default();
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
                Stage::Plan | Stage::Replan | Stage::Reprice => self.plan(book, &mut batch)?,
                Stage::Sweep => self.sweep(book, &mut batch)?,
                Stage::Review => {
                    if let Some(review) = self.reviews.front_mut() {
                        match review.next(book) {
                            Ok(action) => self.issue(book, action, &mut batch),
                            Err(error) => self.block_review(Failure::blocked(
                                "COMMON.ORDER.TERMINAL_UNCONFIRMED",
                                Failure::from(error).message,
                            )),
                        }
                    } else if book.settle_cancel()? {
                        self.replan = true;
                        self.stage = Stage::Replan;
                    } else {
                        self.prepare(book);
                    }
                }
                Stage::Reduce | Stage::Open => {
                    if self.drive_jobs(book, now, &mut batch)? {
                        break;
                    }
                    if self.stage == Stage::Reduce && !self.reduced {
                        if self.jobs.iter().any(|j| j.queue == Queue::Open) {
                            self.open(book);
                        } else {
                            self.stage = Stage::Finish;
                        }
                    } else {
                        book.checkpoint_positions();
                        self.stage = Stage::Refresh;
                    }
                }
                Stage::Refresh => {
                    if book.readable(None) {
                        self.issue(book, Action::RefreshCash, &mut batch);
                    } else {
                        self.refresh_error = Some(Failure::blocked(
                            "COMMON.POSITION.UNCONFIRMED",
                            "委托与成交尚未核清，暂不可用整户持仓",
                        ));
                        self.stage = Stage::Settle;
                    }
                }
                Stage::Settle => self.settle(book),
                Stage::Stopping => {
                    if self.jobs.iter().any(|j| j.pending.is_some()) {
                        break;
                    }
                    let command = if self.stop == Some(true) && book.interruption().is_none() {
                        self.shutdown
                            .get_or_insert_with(|| stop::Shutdown::new(&self.jobs))
                            .next(book, now)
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
        let symbol = &self.symbol;
        let target = if self.queue == Queue::Open {
            self.opening.take()
        } else {
            book.session.execution.symbols[symbol].target()
        }
        .ok_or_else(|| runtime("缺少阶段目标"))?;
        if self.rules.managed() {
            book.start_futures(symbol.clone(), target, self.rules.clear, self.rules.protect)?;
            if book.futures_step(symbol, false)?.is_none() {
                self.queue = Queue::Finished;
            }
        } else if matches!(self.queue, Queue::Reduce(_)) && !(self.rules.dual && self.rules.clear) {
            match book.reduction(symbol, target)? {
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
            book.begin_phase(symbol, target);
        }
        Ok(())
    }

    fn launch(&mut self, book: &mut Resident, now: f64, batch: &mut Batch) -> bool {
        // 新腿不可执行时仍需处理同批其他品种的委托、成交和持久化命令。
        let (start, long, short, ..) = match book.position_quantities(&self.symbol) {
            Ok(p) => p,
            Err(e) => {
                self.fail(e.into());
                return false;
            }
        };
        let id = book.ticket();
        let target = if self.rules.dual && self.rules.clear && short > 0. {
            long
        } else {
            book.session.execution.symbols[&self.symbol]
                .target()
                .unwrap()
        };
        self.leg = Leg {
            id,
            market_volume: Some(0.),
            start,
            started: now,
            buy: target > start,
            side_goal: (self.rules.dual && self.rules.clear && short > 0.).then_some(long),
            ..Default::default()
        };
        batch.commands.push(Command {
            ticket: id,
            leg: id,
            symbol: self.symbol.clone(),
            action: Action::Launch,
        });
        true
    }
}
