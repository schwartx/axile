//! One lock serializes lifecycle transitions, permission checks and delivery.
//! A callback may trade only in the epoch in which its input was accepted.
mod callback;
mod checkpoint;
mod mailbox;
use super::*;
use mailbox::{Mailbox, Pending};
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

#[derive(Default)]
struct Stream {
    last: Option<Arc<PriceData>>,
    last_us: Option<i64>,
    stale_at: Option<i64>,
}
impl Stream {
    fn fresh(&self, now: i64) -> bool {
        self.last_us.is_some() && self.stale_at.is_some_and(|t| now < t)
    }
}

pub(super) struct State {
    epoch: u64,
    mailbox: Mailbox,
    barrier: u64,
    phase: Phase,
    subscribed: bool,
    callback_until: Option<i64>,
    streams: BTreeMap<String, Stream>,
    holdings: BTreeMap<String, PositionQuantities>,
    // 截断该合约在接管前入队的回调、回执以及接管期间到期的定时器。
    withdrawn: BTreeMap<String, (u64, i64)>,
    position: Option<PositionQuantities>,
    fault: Option<String>,
    subscription_error: Option<String>,
    pub checkpoint: Arc<Checkpoint>,
}

impl State {
    pub fn new(mut checkpoint: Checkpoint, spec: &Spec) -> Self {
        Self {
            epoch: 1,
            mailbox: Mailbox::new(checkpoint.processed),
            barrier: u64::MAX,
            phase: Phase::Reconciling,
            subscribed: false,
            callback_until: None,
            streams: if spec.symbol.is_empty() {
                BTreeMap::new()
            } else {
                BTreeMap::from([(spec.symbol.clone(), Stream::default())])
            },
            holdings: BTreeMap::new(),
            withdrawn: std::mem::take(&mut checkpoint.timer_cutoffs)
                .into_iter()
                .map(|(k, t)| (k, (0, t)))
                .collect(),
            position: None,
            fault: None,
            subscription_error: None,
            checkpoint: Arc::new(checkpoint),
        }
    }

    fn live(&self) -> bool {
        !matches!(self.phase, Phase::Stopped | Phase::Failed)
    }
    fn synchronized(&self) -> bool {
        matches!(self.phase, Phase::Running | Phase::Paused)
    }
    pub fn authorized(&self, now: i64, permit: &Permit, symbol: &str, opening: bool) -> bool {
        self.epoch == permit.epoch
            && self.withdrawn.get(symbol).is_none_or(|(seq, cutoff)| {
                permit.sequence > *seq && permit.due_us.is_none_or(|due| due > *cutoff)
            })
            && self.phase == Phase::Running
            && self.checkpoint.processed >= self.barrier
            && (!opening || self.streams.get(symbol).is_some_and(|q| q.fresh(now)))
            && self.callback_until.is_none_or(|end| now < end)
    }
}

impl Slot {
    pub fn symbols(&self) -> Vec<String> {
        self.state.lock().unwrap().streams.keys().cloned().collect()
    }
    pub fn held(&self) -> Vec<String> {
        self.state
            .lock()
            .unwrap()
            .holdings
            .keys()
            .cloned()
            .collect()
    }
    pub fn listens(&self, symbol: &str) -> bool {
        let s = self.state.lock().unwrap();
        s.live() && s.streams.contains_key(symbol)
    }
    pub fn withdraw(&self, symbol: &str, cutoff: i64) {
        let mut s = self.state.lock().unwrap();
        let seq = s.mailbox.sequence;
        let old = s.withdrawn.entry(symbol.into()).or_default();
        *old = (seq, cutoff.max(old.1));
        if let Some(q) = s.streams.get_mut(symbol) {
            q.last_us = None;
        }
        self.revoked.notify_waiters();
    }
    pub fn subscribe(&self, symbols: Vec<String>, add: bool, epoch: u64) -> Result<Vec<String>> {
        if !self.spec.symbol.is_empty() || symbols.iter().any(|k| !valid_symbol(k)) {
            return Err(Error::invalid("仅账户策略可调整订阅，需提供有效合约"));
        }
        let mut s = self.state.lock().unwrap();
        if !s.synchronized() || s.epoch != epoch {
            return Err(Error::unavailable("订阅请求已过期"));
        }
        let now = self.clock.time_us();
        for key in symbols {
            if add {
                s.streams.entry(key).or_insert_with(|| Stream {
                    stale_at: Some(now.saturating_add(self.spec.quote_timeout_us)),
                    ..Default::default()
                });
            } else if s.streams.remove(&key).is_some() {
                let seq = s.mailbox.sequence;
                s.withdrawn.insert(key, (seq, now));
            }
        }
        self.wake.notify_one();
        self.dirty.notify_one();
        Ok(s.streams.keys().cloned().collect())
    }
    pub fn quote(&self, symbol: &str) -> Option<Arc<PriceData>> {
        let s = self.state.lock().unwrap();
        s.streams
            .get(symbol)
            .filter(|q| q.fresh(self.clock.time_us()))?
            .last
            .clone()
    }
    pub fn live(&self) -> bool {
        self.state.lock().unwrap().live()
    }
    pub fn health(&self) -> Health {
        let s = self.state.lock().unwrap();
        Health {
            generation: self.generation,
            phase: s.phase,
            depth: s.mailbox.depth(),
            peak: s.mailbox.peak,
            coalesced: s.mailbox.coalesced,
            last_quote_us: s.streams.values().filter_map(|q| q.last_us).max(),
            subscriptions: s.streams.keys().cloned().collect(),
            subscribed: s.subscribed,
            reconciled: s.synchronized() && s.checkpoint.processed >= s.barrier,
            fresh: s.streams.values().all(|q| q.fresh(self.clock.time_us())),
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
        s.streams.clear();
        s.mailbox.clear();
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
        s.subscription_error = reason.map(String::from);
    }

    pub fn stop(&self) {
        self.retire(&mut self.state.lock().unwrap(), None);
    }
    fn fail(&self, message: String) {
        self.retire(&mut self.state.lock().unwrap(), Some(message));
    }

    fn expire_quote(&self, s: &mut State, symbol: &str, now: i64) {
        let Some(q) = s.streams.get_mut(symbol) else {
            return;
        };
        if q.stale_at.is_some_and(|due| now >= due) {
            q.stale_at = None;
            q.last_us = None;
            if self.spec.symbol.is_empty() {
                s.withdrawn.insert(symbol.into(), (s.mailbox.sequence, now));
                self.revoked.notify_waiters();
                self.enqueue(s, Event::QuoteExpired(symbol.into()), now);
            } else {
                self.revoke(s);
                self.enqueue(s, Event::Stale, now);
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
                let symbol = &q.row.0;
                let Some(stream) = s.streams.get(symbol) else {
                    return;
                };
                if !s.subscribed
                    || q.valid_until_us.is_some_and(|end| end <= now)
                    || stream.last.as_ref().is_some_and(|prev| {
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
                s.streams.get_mut(symbol).unwrap().last = Some(q.clone());
                if !s.synchronized() {
                    return;
                }
                self.expire_quote(&mut s, symbol, now);
                let stream = s.streams.get_mut(symbol).unwrap();
                let deadline = now.saturating_add(self.spec.quote_timeout_us);
                stream.stale_at = Some(q.valid_until_us.map_or(deadline, |end| end.min(deadline)));
                stream.last_us = Some(now);
                self.wake.notify_one();
            }
            Event::Holding(symbol, p) => {
                if !s.synchronized() || s.holdings.get(symbol) == Some(p) {
                    return;
                }
                s.holdings.insert(symbol.clone(), *p);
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
        for q in s.streams.values_mut() {
            q.last_us = None;
            q.stale_at = None;
        }
        // A queued timer hasn't run yet. Re-evaluate its original cutoff
        // after reconciliation instead of firing during the outage.
        s.mailbox.discard_timers(|_| true);
    }

    pub fn reconcile(&self, day: &str, position: PositionQuantities, open: &[OrderRow]) {
        self.restore(day, position, open, BTreeMap::new())
    }
    pub fn restore(
        &self,
        day: &str,
        position: PositionQuantities,
        open: &[OrderRow],
        positions: BTreeMap<String, PositionQuantities>,
    ) {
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
        s.holdings = positions.clone();
        for q in s.streams.values_mut() {
            q.stale_at = Some(now.saturating_add(self.spec.quote_timeout_us));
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
                positions,
                open: open.to_vec(),
                checkpoint,
            },
            now,
        );
        s.barrier = s.mailbox.sequence;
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
        let mut next = s.callback_until;
        if next.is_some_and(|d| d <= now) {
            self.retire(&mut s, Some("常驻插件超时，已撤回权限".into()));
            return None;
        }
        if !s.synchronized() {
            return next;
        }
        let mut expired = Vec::new();
        for (k, q) in &s.streams {
            if let Some(end) = q.stale_at {
                if end <= now {
                    expired.push(k.clone());
                } else {
                    next = Some(next.map_or(end, |n| n.min(end)));
                }
            }
        }
        for symbol in expired {
            self.expire_quote(&mut s, &symbol, now);
        }
        self.next_timers(&mut s, now, next)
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
}
