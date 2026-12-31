use super::*;
use std::panic::{catch_unwind, AssertUnwindSafe};

pub(super) struct Slot {
    pub ledger: Option<crate::runtime::Ledger>,
    pub spec: Spec,
    pub generation: u64,
    pub state: Mutex<State>,
    pub clock: Arc<Clock>,
    pub ready: Condvar,
    pub revoked: Notify,
    pub wake: Arc<Notify>,
    pub dirty: Arc<Notify>,
}

struct Pending {
    input: Delivery,
    epoch: u64,
    receipt: Option<Permit>,
}

pub(super) struct State {
    epoch: u64,
    sequence: u64,
    barrier: u64,
    stale_at: Option<i64>,
    bars: Option<bars::Bars>,
    phase: Phase,
    subscribed: bool,
    queue: VecDeque<Pending>,
    peak: usize,
    coalesced: u64,
    active_since: Option<i64>,
    last: Option<Arc<PriceData>>,
    last_us: Option<i64>,
    position: Option<PositionQuantities>,
    fault: Option<String>,
    subscription_error: Option<String>,
    pub checkpoint: Arc<Checkpoint>,
    queued_timers: std::collections::BTreeSet<String>,
}

impl State {
    pub fn new(checkpoint: Checkpoint, bars: Option<bars::Bars>) -> Self {
        Self {
            epoch: 1,
            sequence: checkpoint.processed,
            barrier: u64::MAX,
            stale_at: None,
            bars,
            phase: Phase::Reconciling,
            subscribed: false,
            queue: VecDeque::new(),
            peak: 0,
            coalesced: 0,
            active_since: None,
            last: None,
            last_us: None,
            position: None,
            fault: None,
            subscription_error: None,
            queued_timers: Default::default(),
            checkpoint: Arc::new(checkpoint),
        }
    }

    fn commit(&mut self, input: &Delivery, context: Context, fired: Option<&String>) -> Result<()> {
        let saved = Arc::make_mut(&mut self.checkpoint);
        if !context.timers.is_empty() {
            let retained = saved
                .timers
                .keys()
                .filter(|k| Some(*k) != fired && !context.timers.contains_key(*k))
                .count();
            if retained + context.timers.values().filter(|t| t.is_some()).count()
                > context.slot.spec.capacity
            {
                return Err(Error::invalid("计时器数量超过上限"));
            }
            self.queue.retain(|p| !matches!(&p.input.event, Event::Timer { key, .. } if context.timers.contains_key(key)));
        }
        if let Some(key) = fired {
            saved.timers.remove(key);
        }
        for (key, value) in context.timers {
            self.queued_timers.remove(&key);
            if let Some(timer) = value {
                saved.timers.insert(key, timer);
            } else {
                saved.timers.remove(&key);
            }
        }
        saved.processed = input.sequence;
        if let Event::Reconciled { day, .. } = &input.event {
            saved.day.clone_from(day);
        }
        if let Some(value) = context.checkpoint {
            saved.payload = value;
        }
        Ok(())
    }

    fn live(&self) -> bool {
        !matches!(self.phase, Phase::Stopped | Phase::Failed)
    }
    fn synchronized(&self) -> bool {
        matches!(self.phase, Phase::Running | Phase::Paused)
    }
    fn bar_deadline(&self) -> Option<i64> {
        self.bars.as_ref().and_then(bars::Bars::deadline)
    }
    fn fresh(&self, spec: &Spec, now: i64) -> bool {
        self.stale_at.is_some_and(|end| now < end)
            && self
                .last_us
                .is_some_and(|t| now.saturating_sub(t) < spec.quote_timeout_us)
    }
    pub fn authorized(&self, spec: &Spec, now: i64, epoch: u64, opening: bool) -> bool {
        self.epoch == epoch
            && self.phase == Phase::Running
            && self.checkpoint.processed >= self.barrier
            && (!opening || self.fresh(spec, now))
            && self
                .active_since
                .is_none_or(|t| now.saturating_sub(t) < spec.callback_timeout_us)
    }
}

impl Slot {
    pub fn live(&self) -> bool {
        self.state.lock().unwrap().live()
    }
    pub fn health(&self) -> Health {
        let s = self.state.lock().unwrap();
        Health {
            generation: self.generation,
            phase: s.phase,
            depth: s.queue.len(),
            peak: s.peak,
            coalesced: s.coalesced,
            last_quote_us: s.last_us,
            subscribed: s.subscribed,
            reconciled: s.synchronized() && s.checkpoint.processed >= s.barrier,
            fresh: s.fresh(&self.spec, self.clock.time_us()),
            processed: s.checkpoint.processed,
            fault: s.fault.clone(),
            subscription_error: s.subscription_error.clone(),
        }
    }

    fn revoke(&self, s: &mut State) {
        s.epoch += 1;
        self.revoked.notify_waiters();
    }

    fn retire(&self, s: &mut State, fault: Option<String>) {
        if !s.live() {
            return;
        }
        self.revoke(s);
        s.phase = if fault.is_some() {
            Phase::Failed
        } else {
            Phase::Stopped
        };
        s.subscribed = false;
        s.fault = fault;
        s.last_us = None;
        s.last = None;
        s.stale_at = None;
        s.queue.clear();
        s.queued_timers.clear();
        self.ready.notify_one();
        self.dirty.notify_one();
        self.wake.notify_one();
    }

    pub fn initializing(&self) -> bool {
        let s = self.state.lock().unwrap();
        s.phase == Phase::Reconciling && s.barrier == u64::MAX
    }

    pub fn subscription_error(&self, reason: Option<&str>) {
        let mut s = self.state.lock().unwrap();
        s.subscription_error = reason
            .filter(|_| s.phase == Phase::Reconciling)
            .map(String::from);
    }

    pub fn stop(&self) {
        self.retire(&mut self.state.lock().unwrap(), None);
    }
    fn fail(&self, message: String) {
        self.retire(&mut self.state.lock().unwrap(), Some(message));
    }

    fn enqueue(&self, s: &mut State, event: Event, now: i64) {
        self.queue(s, event, now, None);
    }

    // 回执保留原请求的期限和权限。等待额度或回报期间发生接管，仍交付结果，但不能借此重新下单。
    pub(super) fn receipt(&self, request_id: u64, result: Value, permit: Permit) {
        let mut s = self.state.lock().unwrap();
        self.queue(
            &mut s,
            Event::Receipt { request_id, result },
            self.clock.time_us(),
            Some(permit),
        );
    }

    fn queue(&self, s: &mut State, event: Event, now: i64, receipt: Option<Permit>) {
        if !s.live() {
            return;
        }
        // Only adjacent snapshots may collapse. Never reorder across a fill or timer.
        if self.spec.quotes == Quotes::Latest
            && matches!(event, Event::Quote(_))
            && s.queue
                .back()
                .is_some_and(|p| matches!(p.input.event, Event::Quote(_)))
        {
            s.queue.pop_back();
            s.coalesced += 1;
        }
        if s.queue.len() >= self.spec.capacity || s.sequence == u64::MAX {
            self.retire(s, Some("事件积压超限，需核对账本并从检查点重建".into()));
            return;
        }
        s.sequence += 1;
        s.queue.push_back(Pending {
            epoch: receipt
                .as_ref()
                .filter(|p| p.epoch != 0)
                .map_or(s.epoch, |p| p.epoch),
            receipt,
            input: Delivery {
                sequence: s.sequence,
                time_us: now,
                event,
            },
        });
        s.peak = s.peak.max(s.queue.len());
        self.ready.notify_one();
    }

    fn expire_quote(&self, s: &mut State, now: i64) {
        if s.stale_at.is_some_and(|due| now >= due) {
            self.revoke(s);
            s.stale_at = None;
            s.last_us = None;
            if let Some(bars) = &mut s.bars {
                bars.reset(now);
            }
            self.enqueue(s, Event::Stale, now);
        }
    }

    fn sample(&self, s: &mut State, time_ms: i64, price: Option<f64>, now: i64) {
        let Some(bars) = &mut s.bars else { return };
        match bars.observe(&self.spec.symbol, time_ms.saturating_mul(1000), price) {
            Ok(Some(bar)) => self.enqueue(s, Event::Bar(bar), now),
            Ok(None) => (),
            Err(e) => self.retire(s, Some(e.message)),
        }
    }

    // 只有盘口不提供成交价的合约才取逐笔，逐笔不能刷新盘口授权。
    pub(super) fn market_trade(&self, time_ms: i64, price: f64, now: i64) {
        let mut s = self.state.lock().unwrap();
        if s.synchronized()
            && s.fresh(&self.spec, now)
            && s.last
                .as_deref()
                .is_some_and(|q| bars::quote_price(q).is_none())
        {
            let previous = s.bar_deadline();
            self.sample(&mut s, time_ms, Some(price), now);
            if previous != s.bar_deadline() {
                self.wake.notify_one();
            }
        }
    }

    pub fn push(&self, event: Event) {
        if matches!(event, Event::Position(None)) {
            return self.invalidate(None);
        }
        let now = self.clock.time_us();
        let mut s = self.state.lock().unwrap();
        if !s.live() {
            return;
        }
        // Startup queries seed the authoritative snapshot. They cannot
        // replay this morning's fills as fresh signals on process restart.
        if s.barrier == u64::MAX {
            return;
        }
        match &event {
            Event::Quote(q) => {
                if !s.subscribed
                    || q.valid_until_us.is_some_and(|end| end <= now)
                    || s.last.as_ref().is_some_and(|prev| {
                        prev.timestamp > q.timestamp
                            || (prev.timestamp == q.timestamp
                                && prev.row == q.row
                                && prev.sim_seq == q.sim_seq)
                    })
                {
                    return;
                }
                // The stream continues while the ledger is unavailable.
                // Remember its watermark so a duplicate cannot reopen trading.
                s.last = Some(q.clone());
                if !s.synchronized() {
                    return;
                }
                self.expire_quote(&mut s, now);
                let deadline = now.saturating_add(self.spec.quote_timeout_us);
                s.stale_at = Some(q.valid_until_us.map_or(deadline, |end| end.min(deadline)));
                s.last_us = Some(now);
                if s.bars.is_some() && !q.valuation_reference {
                    self.sample(&mut s, q.timestamp, bars::quote_price(q), now);
                }
                self.wake.notify_one();
            }
            Event::Position(p) => {
                // Asset and order queries can finish separately. Only the
                // reconciled snapshot may restore a known position.
                if !s.synchronized() || s.position == *p {
                    return;
                }
                s.position = *p;
            }
            Event::Target { .. } | Event::Outcome { .. } | Event::Fill(_) | Event::Order(_) => (),
            _ => return,
        }
        self.enqueue(&mut s, event, now);
    }

    pub fn invalidate(&self, takeover_us: Option<i64>) {
        let mut s = self.state.lock().unwrap();
        if let Some(cutoff) = takeover_us {
            // 解除接管时可能仍在核对。期间到期的信号同样只能交付过期通知。
            Arc::make_mut(&mut s.checkpoint).expire_through(cutoff);
            if s.phase == Phase::Reconciling {
                self.revoke(&mut s);
            }
        }
        if !s.synchronized() {
            return;
        }
        self.suspend(&mut s);
        self.enqueue(&mut s, Event::Position(None), self.clock.time_us());
        self.dirty.notify_one();
    }

    pub fn disconnect(&self) {
        let mut s = self.state.lock().unwrap();
        if !s.subscribed {
            return;
        }
        s.subscribed = false;
        // Keep the watermark across reconnects. A replay of the final
        // pre-disconnect quote cannot establish freshness.
        self.suspend(&mut s);
        self.enqueue(&mut s, Event::Connection(false), self.clock.time_us());
    }

    fn suspend(&self, s: &mut State) {
        self.revoke(s);
        s.phase = Phase::Reconciling;
        s.position = None;
        s.last_us = None;
        s.stale_at = None;
        // A queued timer hasn't run yet. Re-evaluate its original cutoff
        // after reconciliation instead of firing during the outage.
        s.queue.retain(|pending| {
            if let Event::Timer { key, .. } = &pending.input.event {
                s.queued_timers.remove(key);
                return false;
            }
            true
        });
    }

    pub fn reconcile(&self, day: &str, position: PositionQuantities, open: &[OrderRow]) {
        let mut s = self.state.lock().unwrap();
        if s.phase != Phase::Reconciling {
            return;
        }
        let now = self.clock.time_us();
        self.revoke(&mut s);
        s.position = Some(position);
        s.phase = if s.checkpoint.paused {
            Phase::Paused
        } else {
            Phase::Running
        };
        s.stale_at = Some(now.saturating_add(self.spec.quote_timeout_us));
        if let Some(bars) = &mut s.bars {
            bars.reset(now);
        }
        let checkpoint = s.checkpoint.clone();
        if !s.subscribed {
            s.subscribed = true;
            self.enqueue(&mut s, Event::Connection(true), now);
        }
        self.enqueue(
            &mut s,
            Event::Reconciled {
                day: day.into(),
                position,
                open: open.to_vec(),
                checkpoint,
            },
            now,
        );
        s.barrier = s.sequence;
        self.wake.notify_one();
    }

    pub fn pause(&self, pause: bool) -> Result<()> {
        let mut s = self.state.lock().unwrap();
        if !s.live() {
            return Err(Error::unavailable("常驻实例已退出"));
        }
        if s.checkpoint.paused == pause {
            return Ok(());
        }
        self.revoke(&mut s);
        Arc::make_mut(&mut s.checkpoint).paused = pause;
        if s.synchronized() {
            s.phase = if pause { Phase::Paused } else { Phase::Running };
        }
        self.enqueue(
            &mut s,
            if pause { Event::Paused } else { Event::Resumed },
            self.clock.time_us(),
        );
        Ok(())
    }

    pub fn poll(&self, now: i64) -> Option<i64> {
        let mut s = self.state.lock().unwrap();
        if !s.live() {
            return None;
        }
        let mut next = s
            .active_since
            .map(|t| t.saturating_add(self.spec.callback_timeout_us));
        if next.is_some_and(|d| d <= now) {
            self.retire(&mut s, Some("常驻插件超时，已撤回权限".into()));
            return None;
        }
        if !s.synchronized() {
            return next;
        }
        self.expire_quote(&mut s, now);
        if let Some(bar) = s.bars.as_mut().and_then(|bars| bars.seal(now)) {
            self.enqueue(&mut s, Event::Bar(bar), now);
        }
        for end in s.stale_at.into_iter().chain(s.bar_deadline()) {
            next = Some(next.map_or(end, |n| n.min(end)));
        }
        let mut due = Vec::new();
        for (key, timer) in &s.checkpoint.timers {
            if s.queued_timers.contains(key) {
                continue;
            }
            if timer.due_us <= now {
                due.push((
                    timer.due_us,
                    key.clone(),
                    timer.expires_us.is_some_and(|d| now >= d),
                ));
            } else {
                next = Some(next.map_or(timer.due_us, |n| n.min(timer.due_us)));
            }
        }
        due.sort();
        for (due_us, key, expired) in due {
            s.queued_timers.insert(key.clone());
            self.enqueue(
                &mut s,
                Event::Timer {
                    key,
                    due_us,
                    expired,
                },
                now,
            );
        }
        next
    }

    pub fn run(self: Arc<Self>, mut plugin: impl Plugin) {
        let outcome = catch_unwind(AssertUnwindSafe(|| self.consume(&mut plugin)));
        match outcome {
            Ok(Ok(())) => (),
            Ok(Err(e)) => self.fail(e.message),
            Err(_) => self.fail("常驻插件异常退出".into()),
        }
        plugin.on_stop();
    }

    // 插件已返回后，宿主排队等额度、报单、核对回执的时间不计入插件回调预算。
    // 期间断线、失效、停机、过期和队列上限仍然生效。仅供本模块受信任的适配器调用。
    pub(super) fn host_call<T>(&self, call: impl FnOnce() -> T) -> Result<T> {
        let used = {
            let mut s = self.state.lock().unwrap();
            let start = s
                .active_since
                .take()
                .ok_or_else(|| Error::invalid("缺少活动回调"))?;
            let used = self.clock.time_us().saturating_sub(start);
            if !s.live() || used >= self.spec.callback_timeout_us {
                return Err(Error::unavailable("常驻回调已失效"));
            }
            used
        };
        let result = call();
        let mut s = self.state.lock().unwrap();
        if s.live() {
            s.active_since = Some(self.clock.time_us().saturating_sub(used));
            self.wake.notify_one();
        }
        Ok(result)
    }

    fn consume(self: &Arc<Self>, plugin: &mut impl Plugin) -> Result<()> {
        loop {
            let mut s = self.state.lock().unwrap();
            while s.queue.is_empty() && s.live() {
                s = self.ready.wait(s).unwrap();
            }
            if !s.live() {
                return Ok(());
            }
            let Pending {
                mut input,
                mut epoch,
                receipt,
            } = s.queue.pop_front().unwrap();
            let delivery_epoch = epoch;
            let start = self.clock.time_us();
            let mut expires_us = None;
            match &mut input.event {
                Event::Timer { key, expired, .. } => {
                    // A callback can send before it returns. From this point a
                    // checkpoint reader may only restore a non-trading expiry
                    // notice for this key, never another live order opportunity.
                    let Some(timer) = Arc::make_mut(&mut s.checkpoint).timers.get_mut(key) else {
                        s.queued_timers.remove(key);
                        continue;
                    };
                    expires_us = timer.expires_us.replace(timer.due_us);
                    *expired |= expires_us.is_some_and(|end| start >= end);
                    if *expired {
                        epoch = 0;
                    }
                }
                Event::Reconciled { checkpoint, .. } => {
                    *checkpoint = s.checkpoint.clone();
                    epoch = 0;
                }
                Event::Stale | Event::Connection(_) | Event::Position(None) | Event::Paused => {
                    epoch = 0
                }
                _ => (),
            }
            s.active_since = Some(start);
            let disarmed = matches!(input.event, Event::Timer { .. }).then(|| s.checkpoint.clone());
            drop(s);
            self.wake.notify_one();
            if let Some(c) = disarmed {
                self.host_call(|| plugin.persist(&c, self.generation))??;
            }
            let mut context = Context {
                slot: self.clone(),
                permit: receipt.unwrap_or_else(|| Permit {
                    slot: Arc::downgrade(self),
                    expires_us,
                    epoch,
                }),
                timers: BTreeMap::new(),
                checkpoint: None,
            };
            plugin.on_event(&input, &mut context)?;
            let mut s = self.state.lock().unwrap();
            let active = s.active_since.take().unwrap_or(start);
            if !s.live() {
                return Ok(());
            }
            if self.clock.time_us().saturating_sub(active) >= self.spec.callback_timeout_us {
                return Err(Error::unavailable("常驻插件超时"));
            }
            let fired = if let Event::Timer { key, .. } = &input.event {
                s.queued_timers.remove(key);
                Some(key)
            } else {
                None
            };
            // Commit the payload, timer changes and processed sequence together.
            // Discard a stale result even when reconciliation raced the callback.
            let committed = delivery_epoch == s.epoch;
            let changed = fired.is_some()
                || context.checkpoint.is_some()
                || !context.timers.is_empty()
                || matches!(
                    input.event,
                    Event::Reconciled { .. } | Event::Bar(_) | Event::Paused | Event::Resumed
                );
            if committed {
                s.commit(&input, context, fired)?;
            }
            let durable = (committed && changed).then(|| s.checkpoint.clone());
            drop(s);
            if let Some(c) = durable {
                plugin.persist(&c, self.generation)?;
            }
            self.wake.notify_one();
            self.record(&input, committed);
        }
    }
}
