use super::*;
use std::panic::{catch_unwind, AssertUnwindSafe};

pub(super) struct Slot {
    pub ledger: Option<crate::runtime::Ledger>,
    pub spec: Spec,
    pub generation: u64,
    pub state: Mutex<State>,
    pub clock: Arc<Clock>,
    pub ready: Condvar,
    pub wake: Arc<Notify>,
    pub dirty: Arc<Notify>,
}

struct Pending {
    input: Delivery,
    epoch: u64,
}

pub(super) struct State {
    epoch: u64,
    sequence: u64,
    barrier: u64,
    stale_at: Option<i64>,
    alarm: bool,
    phase: Phase,
    paused: bool,
    subscribed: bool,
    queue: VecDeque<Pending>,
    peak: usize,
    coalesced: u64,
    active_since: Option<i64>,
    last: Option<Arc<PriceData>>,
    last_us: Option<i64>,
    position: Option<Option<PositionQuantities>>,
    fault: Option<String>,
    subscription_error: Option<String>,
    pub checkpoint: Arc<Checkpoint>,
    timers: BTreeMap<String, Timer>,
}

impl State {
    pub fn new(checkpoint: Checkpoint) -> Self {
        Self {
            epoch: 1,
            sequence: checkpoint.processed,
            barrier: u64::MAX,
            stale_at: None,
            alarm: false,
            phase: Phase::Reconciling,
            paused: checkpoint.paused,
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
            timers: checkpoint.timers.clone(),
            checkpoint: Arc::new(checkpoint),
        }
    }

    fn live(&self) -> bool {
        !matches!(self.phase, Phase::Stopped | Phase::Failed)
    }
    fn synchronized(&self) -> bool {
        matches!(self.phase, Phase::Running | Phase::Paused)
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
            && self.position.is_some_and(|p| p.is_some())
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

    fn retire(&self, s: &mut State, fault: Option<String>) {
        if !s.live() {
            return;
        }
        s.epoch += 1;
        s.phase = if fault.is_some() {
            Phase::Failed
        } else {
            Phase::Stopped
        };
        s.subscribed = false;
        s.alarm = fault.is_some();
        s.fault = fault;
        s.last_us = None;
        s.queue.clear();
        s.timers.clear();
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
        if s.live() {
            s.subscription_error = reason.map(String::from);
        }
    }

    pub fn take_alarm(&self) -> Option<String> {
        let mut s = self.state.lock().unwrap();
        if std::mem::take(&mut s.alarm) {
            s.fault.clone()
        } else {
            None
        }
    }

    pub fn stop(&self) {
        self.retire(&mut self.state.lock().unwrap(), None);
    }
    fn fail(&self, message: String) {
        self.retire(&mut self.state.lock().unwrap(), Some(message));
    }

    fn enqueue(&self, s: &mut State, event: Event, now: i64) {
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
            epoch: s.epoch,
            input: Delivery {
                sequence: s.sequence,
                time_us: now,
                event,
            },
        });
        s.peak = s.peak.max(s.queue.len());
        self.ready.notify_one();
    }

    pub fn push(&self, event: Event) {
        if matches!(event, Event::Position(None)) {
            return self.invalidate();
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
                if s.stale_at.is_some_and(|due| now >= due) {
                    s.epoch += 1;
                    self.enqueue(&mut s, Event::Stale, now);
                }
                let deadline = now.saturating_add(self.spec.quote_timeout_us);
                s.stale_at = Some(q.valid_until_us.map_or(deadline, |end| end.min(deadline)));
                s.last_us = Some(now);
                self.wake.notify_one();
            }
            Event::Position(p) => {
                // Asset and order queries can finish separately. Only the
                // reconciled snapshot may restore a known position.
                if !s.synchronized() || s.position == Some(*p) {
                    return;
                }
                s.position = Some(*p);
            }
            Event::Target { .. } | Event::Outcome { .. } | Event::Fill(_) | Event::Order(_) => (),
            _ => return,
        }
        self.enqueue(&mut s, event, now);
    }

    pub fn invalidate(&self) {
        let mut s = self.state.lock().unwrap();
        if !s.synchronized() {
            return;
        }
        Self::suspend(&mut s);
        if s.position != Some(None) {
            s.position = Some(None);
            self.enqueue(&mut s, Event::Position(None), self.clock.time_us());
        }
        self.dirty.notify_one();
    }

    pub fn disconnect(&self) {
        let mut s = self.state.lock().unwrap();
        if !s.subscribed {
            return;
        }
        s.subscribed = false;
        s.last = None;
        Self::suspend(&mut s);
        self.enqueue(&mut s, Event::Connection(false), self.clock.time_us());
    }

    fn suspend(s: &mut State) {
        s.epoch += 1;
        s.phase = Phase::Reconciling;
        s.last_us = None;
        s.stale_at = None;
        // A queued timer hasn't run yet. Re-evaluate its original cutoff
        // after reconciliation instead of firing during the outage.
        let mut waiting = Vec::new();
        s.queue.retain(|p| {
            if let Event::Timer { key, .. } = &p.input.event {
                waiting.push(key.clone());
                false
            } else {
                true
            }
        });
        for key in waiting {
            if let Some(timer) = s.checkpoint.timers.get(&key).cloned() {
                s.timers.insert(key, timer);
            }
        }
    }

    pub fn reconcile(&self, day: &str, position: PositionQuantities, open: &[OrderRow]) {
        let mut s = self.state.lock().unwrap();
        if s.phase != Phase::Reconciling {
            return;
        }
        let now = self.clock.time_us();
        s.epoch += 1;
        s.position = Some(Some(position));
        s.phase = if s.paused {
            Phase::Paused
        } else {
            Phase::Running
        };
        s.stale_at = Some(now.saturating_add(self.spec.quote_timeout_us));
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
        if s.paused == pause {
            return Ok(());
        }
        s.epoch += 1;
        s.paused = pause;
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
        if let Some(end) = s.stale_at {
            if end <= now {
                s.epoch += 1;
                s.stale_at = None;
                s.last_us = None;
                self.enqueue(&mut s, Event::Stale, now);
            } else {
                next = Some(next.map_or(end, |n| n.min(end)));
            }
        }
        let mut due = Vec::new();
        for (key, timer) in &s.timers {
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
            s.timers.remove(&key);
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
            } = s.queue.pop_front().unwrap();
            let delivery_epoch = epoch;
            let start = self.clock.time_us();
            let mut expires_us = None;
            match &mut input.event {
                Event::Timer { key, expired, .. } => {
                    expires_us = s.checkpoint.timers.get(key).and_then(|t| t.expires_us);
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
            drop(s);
            self.wake.notify_one();
            let mut context = Context {
                slot: self.clone(),
                permit: Permit {
                    slot: Arc::downgrade(self),
                    expires_us,
                    epoch,
                },
                timers: BTreeMap::new(),
                checkpoint: None,
            };
            plugin.on_event(&input, &mut context)?;
            let mut s = self.state.lock().unwrap();
            s.active_since = None;
            if !s.live() {
                return Ok(());
            }
            if self.clock.time_us().saturating_sub(start) >= self.spec.callback_timeout_us {
                return Err(Error::unavailable("常驻插件超时"));
            }
            // A callback can straddle disconnect/reconciliation. Never install
            // deferred work from an old generation into the new one.
            if delivery_epoch != s.epoch {
                context.timers.clear();
                context.checkpoint = None;
            }
            let fired = if let Event::Timer { key, .. } = &input.event {
                Some(key)
            } else {
                None
            };
            if !context.timers.is_empty() {
                let retained = s
                    .checkpoint
                    .timers
                    .keys()
                    .filter(|k| Some(*k) != fired && !context.timers.contains_key(*k))
                    .count();
                if retained + context.timers.values().filter(|t| t.is_some()).count()
                    > self.spec.capacity
                {
                    return Err(Error::invalid("计时器数量超过上限"));
                }
                s.queue.retain(|p|!matches!(&p.input.event,Event::Timer{key,..} if context.timers.contains_key(key)));
            }
            if let Event::Timer { key, .. } = &input.event {
                Arc::make_mut(&mut s.checkpoint).timers.remove(key);
            }
            for (key, value) in context.timers {
                if let Some(t) = value {
                    Arc::make_mut(&mut s.checkpoint)
                        .timers
                        .insert(key.clone(), t.clone());
                    s.timers.insert(key, t);
                } else {
                    Arc::make_mut(&mut s.checkpoint).timers.remove(&key);
                    s.timers.remove(&key);
                }
            }
            let saved = Arc::make_mut(&mut s.checkpoint);
            saved.processed = input.sequence;
            if let Event::Reconciled { day, .. } = &input.event {
                saved.day = day.clone();
            }
            if let Some(value) = context.checkpoint {
                saved.payload = value;
            }
            drop(s);
            self.wake.notify_one();
            self.record(&input);
        }
    }
}
