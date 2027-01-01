//! One lock serializes lifecycle transitions, permission checks and delivery.
//! A callback may trade only in the epoch in which its input was accepted.
mod callback;
mod checkpoint;
mod mailbox;
use super::*;
use mailbox::Mailbox;
use std::panic::{catch_unwind, AssertUnwindSafe};

pub(super) trait Handler {
    fn on_event(&mut self, input: &Delivery, ctx: &mut Context) -> Result<()>;
    fn persist(&mut self, _checkpoint: &Checkpoint, _generation: u64) -> Result<()> {
        Ok(())
    }
}

pub(super) struct Slot {
    pub ledger: crate::runtime::Ledger,
    pub api: TradingApi,
    pub schedule: MarketSchedule,
    pub state: Mutex<State>,
    pub clock: Arc<Clock>,
    pub ready: Condvar,
    pub revoked: Notify,
    pub wake: Arc<Notify>,
    pub dirty: Arc<Notify>,
}

#[derive(Default)]
struct Contract {
    // 只持有账户已校验推送的引用。退订后仍需拒绝旧回执和迟到的计时器。
    subscribed: bool,
    through: u64,
    cutoff: i64,
    last: Option<Arc<PriceData>>,
    last_us: Option<i64>,
    stale_at: Option<i64>,
    transition: Option<i64>,
    closed: bool,
}
impl Contract {
    fn revoke(&mut self, seq: u64, cutoff: i64) {
        self.through = seq;
        self.cutoff = self.cutoff.max(cutoff);
        self.last_us = None;
    }

    fn fresh(&self, now: i64) -> bool {
        !self.closed
            && self.transition.is_none_or(|t| now < t)
            && self.last_us.is_some()
            && self.stale_at.is_some_and(|t| now < t)
    }
}

pub(super) struct State {
    epoch: u64,
    mailbox: Mailbox,
    barrier: u64,
    phase: Phase,
    paused: bool,
    subscribed: bool,
    callback_until: Option<i64>,
    prune: bool,
    contracts: BTreeMap<String, Contract>,
    fault: Option<String>,
    subscription_error: Option<String>,
    pub checkpoint: Arc<Checkpoint>,
}

impl State {
    pub fn new(checkpoint: Checkpoint, api: &TradingApi, paused: bool) -> Self {
        let mut contracts = BTreeMap::<String, Contract>::new();
        if let Some(symbol) = api.contract().filter(|_| api.leg().is_none()) {
            contracts.entry(symbol.into()).or_default().subscribed = true;
        }
        Self {
            epoch: 1,
            mailbox: Mailbox::new(checkpoint.processed),
            barrier: if api.leg().is_some() { 0 } else { u64::MAX },
            phase: if api.leg().is_some() {
                Phase::Running
            } else {
                Phase::Reconciling
            },
            paused,
            subscribed: false,
            callback_until: None,
            prune: false,
            contracts,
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
    fn symbols(&self) -> Vec<String> {
        self.contracts
            .iter()
            .filter(|(_, c)| c.subscribed)
            .map(|(k, _)| k.clone())
            .collect()
    }

    pub fn authorized(&self, now: i64, permit: &Permit, symbol: &str, opening: bool) -> bool {
        let contract = self.contracts.get(symbol);
        self.epoch == permit.epoch
            && contract.is_none_or(|c| {
                c.transition.is_none_or(|boundary| now < boundary)
                    && permit.sequence > c.through
                    && permit.due_us.is_none_or(|due| due > c.cutoff)
            })
            && self.phase == Phase::Running
            && self.checkpoint.processed >= self.barrier
            && (!opening || contract.is_some_and(|q| q.fresh(now)))
            && self.callback_until.is_none_or(|end| now < end)
    }
}

impl Slot {
    pub fn symbols(&self) -> Vec<String> {
        self.state.lock().unwrap().symbols()
    }

    pub fn listens(&self, symbol: &str) -> bool {
        self.state
            .lock()
            .unwrap()
            .contracts
            .get(symbol)
            .is_some_and(|c| c.subscribed)
    }

    pub fn withdraw(&self, symbol: &str, cutoff: i64) {
        let mut s = self.state.lock().unwrap();
        let seq = s.mailbox.sequence;
        s.prune = true;
        s.contracts
            .entry(symbol.into())
            .or_default()
            .revoke(seq, cutoff);
        self.revoked.notify_waiters();
    }
    pub fn subscribe(&self, symbols: Vec<String>, add: bool, epoch: u64) -> Result<Vec<String>> {
        if self.api.contract().is_some() || symbols.iter().any(|k| !valid_symbol(k)) {
            return Err(Error::invalid("仅账户策略可调整订阅，需提供有效合约"));
        }
        let mut s = self.state.lock().unwrap();
        if !s.synchronized() || s.epoch != epoch {
            return Err(Error::unavailable("订阅请求已过期"));
        }
        let now = self.clock.time_us();
        let seq = s.mailbox.sequence;
        for key in symbols {
            if !add && !s.contracts.contains_key(&key) {
                continue;
            }
            let c = s.contracts.entry(key).or_default();
            if c.subscribed == add {
                continue;
            }
            c.subscribed = add;
            c.transition = None;
            c.closed = false;
            c.stale_at = add.then(|| now.saturating_add(QUOTE_TIMEOUT_US));
            if !add {
                c.revoke(seq, now);
                c.last = None;
                s.prune = true;
            }
        }
        self.wake.notify_one();
        self.dirty.notify_one();
        Ok(s.symbols())
    }
    pub fn quote(&self, symbol: &str) -> Option<Arc<PriceData>> {
        let s = self.state.lock().unwrap();
        s.contracts
            .get(symbol)
            .filter(|q| q.fresh(self.clock.time_us()))?
            .last
            .clone()
    }
    pub fn phase(&self) -> Phase {
        self.state.lock().unwrap().phase
    }
    pub fn live(&self) -> bool {
        self.state.lock().unwrap().live()
    }
    pub fn health(&self) -> Health {
        let s = self.state.lock().unwrap();
        Health {
            generation: self.api.owner().instance.get(),
            phase: s.phase,
            depth: s.mailbox.depth(),
            peak: s.mailbox.peak,
            last_quote_us: s.contracts.values().filter_map(|q| q.last_us).max(),
            subscriptions: s.symbols(),
            subscribed: s.subscribed,
            reconciled: s.synchronized() && s.checkpoint.processed >= s.barrier,
            fresh: s
                .contracts
                .values()
                .filter(|c| c.subscribed)
                .all(|q| q.fresh(self.clock.time_us())),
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
        s.contracts.clear();
        s.mailbox.clear();
        self.ready.notify_one();
        if self.api.leg().is_none() {
            self.dirty.notify_one();
        }
        self.wake.notify_one();
    }

    pub fn subscribed(&self) -> bool {
        self.state.lock().unwrap().subscribed
    }
    pub fn initializing(&self) -> bool {
        let s = self.state.lock().unwrap();
        s.phase == Phase::Reconciling && s.barrier == u64::MAX
    }

    pub fn subscription_error(&self, reason: Option<&str>) {
        let mut s = self.state.lock().unwrap();
        s.subscription_error = reason
            .filter(|_| s.contracts.values().any(|c| c.subscribed))
            .map(String::from);
    }

    pub fn stop(&self) {
        self.retire(&mut self.state.lock().unwrap(), None);
    }
    fn fail(&self, message: String) {
        self.retire(&mut self.state.lock().unwrap(), Some(message));
    }

    // 只在订阅、重连或到达边界时查日历。回放时可能一步跳过整个休市段。
    fn session(&self, s: &mut State, symbol: &str, now: i64) {
        if self.schedule == MarketSchedule::Unrestricted {
            return;
        }
        let Some(c) = s.contracts.get_mut(symbol) else {
            return;
        };
        if !c.subscribed || c.transition.is_some_and(|t| now < t) {
            return;
        }
        let point = crate::runtime::clock::local(now);
        let limit = point + chrono::Duration::days(31);
        let (since, next) = match self.schedule.next_window(symbol, point, limit) {
            Ok(Some((start, end, _))) if start <= point => {
                (Some(start.timestamp_micros()), Some(end.timestamp_micros()))
            }
            Ok(Some((start, _, _))) => (None, Some(start.timestamp_micros())),
            // 无法确定下次开盘时保持禁用，在下一个自然日重新读取日历。
            _ => (None, None),
        };
        let open = since.is_some();
        let previous = c.transition.replace(next.unwrap_or_else(|| {
            (axile_accounting::market::midnight(point) + chrono::Duration::days(1))
                .timestamp_micros()
        }));
        c.closed = !open;
        c.stale_at = open.then(|| now.saturating_add(QUOTE_TIMEOUT_US));
        if let Some(boundary) = previous {
            c.revoke(s.mailbox.sequence, since.unwrap_or(boundary) - 1);
            self.revoked.notify_waiters();
        }
        self.enqueue(
            s,
            Event::Session {
                symbol: symbol.into(),
                open,
                until_us: next,
            },
            now,
        );
    }

    fn expire_quote(&self, s: &mut State, symbol: &str, now: i64) {
        let Some(q) = s.contracts.get_mut(symbol) else {
            return;
        };
        if q.stale_at.is_some_and(|due| now >= due) {
            q.stale_at = None;
            if self.api.contract().is_none() {
                q.revoke(s.mailbox.sequence, now);
                self.revoked.notify_waiters();
            } else {
                q.last_us = None;
                self.revoke(s);
            }
            self.enqueue(s, Event::Stale(symbol.into()), now);
        }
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
                let symbol = &q.row.0;
                let Some(stream) = s.contracts.get(symbol) else {
                    return;
                };
                if !s.subscribed
                    || !stream.subscribed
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
                s.contracts.get_mut(symbol).unwrap().last = Some(q.clone());
                if !s.synchronized() {
                    return;
                }
                self.session(&mut s, symbol, now);
                self.expire_quote(&mut s, symbol, now);
                let Some(stream) = s.contracts.get_mut(symbol) else {
                    return;
                };
                let deadline = now.saturating_add(QUOTE_TIMEOUT_US);
                stream.stale_at = (!stream.closed)
                    .then(|| q.valid_until_us.map_or(deadline, |end| end.min(deadline)));
                stream.last_us = Some(now);
                self.wake.notify_one();
            }
            Event::Position(Some(_)) if s.synchronized() => (),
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
        for q in s.contracts.values_mut() {
            q.last_us = None;
            q.stale_at = None;
        }
        // A queued timer hasn't run yet. Re-evaluate its original cutoff
        // after reconciliation instead of firing during the outage.
        s.mailbox.discard_timers(|_| true);
    }

    pub fn restore(&self, book: &axile_accounting::resident::Resident) -> bool {
        let contract = self.api.contract();
        let (position, positions) = match contract {
            Some(k) => {
                let Some(p) = book.reconciled_position(k) else {
                    return false;
                };
                (Some(p), BTreeMap::new())
            }
            None => {
                let Some(all) = book.reconciled_positions() else {
                    return false;
                };
                (None, all)
            }
        };
        let open = book.session.active(contract, true);
        let mut s = self.state.lock().unwrap();
        if s.phase != Phase::Reconciling {
            return true;
        }
        let now = self.clock.time_us();
        self.revoke(&mut s);
        s.phase = if s.paused {
            Phase::Paused
        } else {
            Phase::Running
        };
        for q in s.contracts.values_mut().filter(|c| c.subscribed) {
            q.transition = None;
            q.stale_at = Some(now.saturating_add(QUOTE_TIMEOUT_US));
        }
        if !s.subscribed {
            s.subscribed = true;
            self.enqueue(&mut s, Event::Connection(true), now);
        }
        self.enqueue(
            &mut s,
            Event::Reconciled {
                day: book.current_trading_day().into(),
                position,
                positions,
                open,
            },
            now,
        );
        s.barrier = s.mailbox.sequence;
        self.wake.notify_one();
        true
    }

    pub fn pause(&self, pause: bool) -> Result<()> {
        let mut s = self.state.lock().unwrap();
        if !s.live() {
            return Err(Error::unavailable("常驻实例已退出"));
        }
        if s.paused == pause {
            return Ok(());
        }
        self.revoke(&mut s);
        s.paused = pause;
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
        if self.schedule != MarketSchedule::Unrestricted {
            let transitions = s
                .contracts
                .iter()
                .filter(|(_, c)| c.subscribed && c.transition.is_none_or(|t| t <= now))
                .map(|(k, _)| k.clone())
                .collect::<Vec<_>>();
            for symbol in transitions {
                self.session(&mut s, &symbol, now);
            }
        }
        let mut expired = Vec::new();
        for (k, q) in &s.contracts {
            if let Some(t) = q.transition {
                next = Some(next.map_or(t, |n| n.min(t)));
            }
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

    pub fn run(self: Arc<Self>, mut plugin: plugin::Adapter) {
        let outcome = catch_unwind(AssertUnwindSafe(|| self.drain(&mut plugin)));
        match outcome {
            Ok(Ok(())) => (),
            Ok(Err(e)) => self.fail(e.message),
            Err(_) => self.fail("常驻插件异常退出".into()),
        }
        plugin.on_stop();
    }
}
