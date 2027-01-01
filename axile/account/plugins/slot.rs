//! One lock serializes lifecycle transitions, permission checks and delivery.
//! A callback may trade only in the epoch in which its input was accepted.
mod callback;
mod checkpoint;
mod mailbox;
use super::*;
use mailbox::Mailbox;

pub(super) type Slot = Instance<Callback, plugin::Adapter, Events>;
type State = instance::State<Events>;

pub(super) struct Callback {
    pub ledger: crate::runtime::Ledger,
    pub schedule: MarketSchedule,
    pub revoked: Notify,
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
}
impl Contract {
    fn revoke(&mut self, seq: u64, cutoff: i64) {
        self.through = seq;
        self.cutoff = self.cutoff.max(cutoff);
        self.last_us = None;
    }

    fn fresh(&self, now: i64) -> bool {
        self.last_us.is_some() && self.stale_at.is_some_and(|t| now < t)
    }
}

pub(super) struct Events {
    epoch: u64,
    mailbox: Mailbox,
    barrier: u64,
    paused: bool,
    subscribed: bool,
    callback_until: Option<i64>,
    wake_at: Option<i64>,
    prune: bool,
    contracts: BTreeMap<String, Contract>,
    subscription_error: Option<String>,
    pub checkpoint: Arc<Checkpoint>,
}

impl Events {
    pub fn new(checkpoint: Checkpoint, api: &TradingApi, paused: bool) -> Self {
        let mut contracts = BTreeMap::<String, Contract>::new();
        if let Some(symbol) = api.contract() {
            contracts.entry(symbol.into()).or_default().subscribed = true;
        }
        Self {
            epoch: 1,
            mailbox: Mailbox::new(checkpoint.processed),
            barrier: u64::MAX,
            paused,
            subscribed: false,
            callback_until: None,
            wake_at: None,
            prune: false,
            contracts,
            subscription_error: None,
            checkpoint: Arc::new(checkpoint),
        }
    }
}
impl State {
    fn synchronized(&self) -> bool {
        matches!(self.phase, Phase::Running | Phase::Paused)
    }
    fn symbols(&self) -> Vec<String> {
        self.input
            .contracts
            .iter()
            .filter(|(_, c)| c.subscribed)
            .map(|(k, _)| k.clone())
            .collect()
    }

    pub fn authorized(&self, now: i64, permit: &Permit, symbol: &str, opening: bool) -> bool {
        let contract = self.input.contracts.get(symbol);
        self.input.epoch == permit.epoch
            && contract.is_none_or(|c| {
                permit.sequence > c.through && permit.due_us.is_none_or(|due| due > c.cutoff)
            })
            && self.phase == Phase::Running
            && self.input.checkpoint.processed >= self.input.barrier
            && (!opening || contract.is_some_and(|q| q.fresh(now)))
            && self.input.callback_until.is_none_or(|end| now < end)
    }
}

impl Slot {
    // 推迟截止时间沿用旧唤醒。仅更早的任务需要打断账户时钟。
    fn wake_by(&self, s: &mut State, at: i64) {
        if s.input.wake_at.is_none_or(|next| at < next) {
            s.input.wake_at = Some(at);
            self.wake.notify_one();
        }
    }

    pub fn symbols(&self) -> Vec<String> {
        self.state.lock().unwrap().symbols()
    }

    pub fn listens(&self, symbol: &str) -> bool {
        self.state
            .lock()
            .unwrap()
            .input
            .contracts
            .get(symbol)
            .is_some_and(|c| c.subscribed)
    }

    pub fn withdraw(&self, symbol: &str, cutoff: i64) {
        let mut s = self.state.lock().unwrap();
        let seq = s.input.mailbox.sequence;
        s.input.prune = true;
        s.input
            .contracts
            .entry(symbol.into())
            .or_default()
            .revoke(seq, cutoff);
        self.host.revoked.notify_waiters();
    }
    pub fn subscribe(&self, symbols: Vec<String>, add: bool, epoch: u64) -> Result<Vec<String>> {
        if self.api.contract().is_some() || symbols.iter().any(|k| !valid_symbol(k)) {
            return Err(Error::invalid("仅账户策略可调整订阅，需提供有效合约"));
        }
        let mut s = self.state.lock().unwrap();
        if !s.synchronized() || s.input.epoch != epoch {
            return Err(Error::unavailable("订阅请求已过期"));
        }
        let now = self.clock.time_us();
        let seq = s.input.mailbox.sequence;
        for key in symbols {
            if !add && !s.input.contracts.contains_key(&key) {
                continue;
            }
            let c = s.input.contracts.entry(key).or_default();
            if c.subscribed == add {
                continue;
            }
            c.subscribed = add;
            c.stale_at = add.then(|| now.saturating_add(QUOTE_TIMEOUT_US));
            if !add {
                c.revoke(seq, now);
                c.last = None;
                s.input.prune = true;
            }
        }
        if add {
            self.wake_by(&mut s, now.saturating_add(QUOTE_TIMEOUT_US));
        }
        self.host.dirty.notify_one();
        Ok(s.symbols())
    }
    pub fn quote(&self, symbol: &str) -> Option<Arc<PriceData>> {
        let s = self.state.lock().unwrap();
        s.input
            .contracts
            .get(symbol)
            .filter(|q| q.fresh(self.clock.time_us()))?
            .last
            .clone()
    }
    pub fn phase(&self) -> Phase {
        self.state.lock().unwrap().phase
    }
    pub fn health(&self) -> Health {
        let s = self.state.lock().unwrap();
        Health {
            generation: self.api.owner().instance.get(),
            phase: s.phase,
            depth: s.input.mailbox.depth(),
            peak: s.input.mailbox.peak,
            last_quote_us: s.input.contracts.values().filter_map(|q| q.last_us).max(),
            subscriptions: s.symbols(),
            subscribed: s.input.subscribed,
            reconciled: s.synchronized() && s.input.checkpoint.processed >= s.input.barrier,
            fresh: s
                .input
                .contracts
                .values()
                .filter(|c| c.subscribed)
                .all(|q| q.fresh(self.clock.time_us())),
            processed: s.input.checkpoint.processed,
            fault: s.fault.clone(),
            subscription_error: s.input.subscription_error.clone(),
        }
    }

    fn revoke(&self, s: &mut State) {
        s.input.epoch += 1;
        self.host.revoked.notify_waiters();
    }

    fn retire(&self, s: &mut State, fault: Option<String>) {
        if !s.retire(fault) {
            return;
        }
        self.cleanup(s);
    }

    fn cleanup(&self, s: &mut State) {
        self.revoke(s);
        s.input.subscribed = false;
        s.input.contracts.clear();
        s.input.mailbox.clear();
        self.host.dirty.notify_one();
        self.wake.notify_one();
    }

    pub fn subscribed(&self) -> bool {
        self.state.lock().unwrap().input.subscribed
    }
    pub fn initializing(&self) -> bool {
        let s = self.state.lock().unwrap();
        s.phase == Phase::Reconciling && s.input.barrier == u64::MAX
    }

    pub fn subscription_error(&self, reason: Option<&str>) {
        let mut s = self.state.lock().unwrap();
        s.input.subscription_error = reason
            .filter(|_| s.input.contracts.values().any(|c| c.subscribed))
            .map(String::from);
    }

    pub fn stop(&self) {
        self.retire(&mut self.state.lock().unwrap(), None);
    }
    pub fn dispatch(self: Arc<Self>) {
        // 失败原因和清空订阅、队列必须同时对外可见。
        let _ = self.drive(
            |plugin| crate::runtime::execution::native::task::run_ready(|| self.deliver(plugin)),
            |s| {
                if !s.live() {
                    self.cleanup(s);
                } else if s.input.mailbox.depth() != 0 {
                    self.wake.notify_one();
                }
            },
        );
    }

    // 正常休市不产生断流告警。下一次检查从复市开始计时，回放可能跨过整个休市段。
    fn expire_quote(&self, s: &mut State, symbol: &str, now: i64) -> Option<i64> {
        let q = s.input.contracts.get_mut(symbol)?;
        let due = q.stale_at?;
        if now < due {
            return Some(due);
        }
        q.stale_at = None;
        if self.host.schedule != MarketSchedule::Unrestricted {
            let point = crate::runtime::clock::local(now);
            let until = point + chrono::Duration::days(31);
            let next = self
                .host
                .schedule
                .next_window(symbol, point, until)
                .ok()
                .flatten();
            // 首帧等待从订阅或重连算起；如果当时正在休市，从开盘起算。
            let since = q.last_us.unwrap_or(due.saturating_sub(QUOTE_TIMEOUT_US));
            if next.is_none_or(|(start, ..)| start.timestamp_micros() > since) {
                if q.last_us.is_some() {
                    q.revoke(s.input.mailbox.sequence, due.saturating_sub(1));
                    self.host.revoked.notify_waiters();
                }
                q.stale_at = next
                    .map(|(open, _, _)| open.timestamp_micros().saturating_add(QUOTE_TIMEOUT_US));
                return q.stale_at;
            }
        }
        if self.api.contract().is_none() {
            q.revoke(s.input.mailbox.sequence, now);
            self.host.revoked.notify_waiters();
        } else {
            q.last_us = None;
            self.revoke(s);
        }
        self.enqueue(s, Event::Stale(symbol.into()), now);
        None
    }

    pub fn push_quote(&self, q: Arc<PriceData>, session: Option<MarketSession>) {
        let symbol = &q.row.0;
        let now = self.clock.time_us();
        let mut s = self.state.lock().unwrap();
        if !s.live() || !s.input.subscribed || s.input.barrier == u64::MAX {
            return;
        }
        let Some(stream) = s.input.contracts.get_mut(symbol) else {
            return;
        };
        if !stream.subscribed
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
        // 保留推送水位，断线重放的最后一帧不能恢复交易权限。
        stream.last = Some(q.clone());
        if !s.synchronized() {
            return;
        }
        self.expire_quote(&mut s, symbol, now);
        let Some(stream) = s.input.contracts.get_mut(symbol) else {
            return;
        };
        if let Some(market) = session {
            let end = now
                .saturating_add(QUOTE_TIMEOUT_US)
                .min(market.closes.map_or(i64::MAX, |t| t.timestamp_micros()))
                .min(q.valid_until_us.unwrap_or(i64::MAX));
            stream.last_us = Some(now);
            stream.stale_at = Some(end);
            self.wake_by(&mut s, end);
        } else {
            stream.last_us = None;
        }
        self.enqueue(&mut s, Event::Quote(q), now);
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
        if s.input.barrier == u64::MAX {
            return;
        }
        match &event {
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
        self.host.dirty.notify_one();
    }

    pub fn disconnect(&self) {
        let mut s = self.state.lock().unwrap();
        if !s.input.subscribed {
            return;
        }
        s.input.subscribed = false;
        // Keep the watermark across reconnects. A replay of the final
        // pre-disconnect quote cannot establish freshness.
        self.suspend(&mut s);
        self.enqueue(&mut s, Event::Connection(false), self.clock.time_us());
    }

    fn suspend(&self, s: &mut State) {
        self.revoke(s);
        s.phase = Phase::Reconciling;
        for q in s.input.contracts.values_mut() {
            q.last_us = None;
            q.stale_at = None;
        }
        // A queued timer hasn't run yet. Re-evaluate its original cutoff
        // after reconciliation instead of firing during the outage.
        s.input.mailbox.discard_timers(|_| true);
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
        s.phase = if s.input.paused {
            Phase::Paused
        } else {
            Phase::Running
        };
        for q in s.input.contracts.values_mut().filter(|c| c.subscribed) {
            q.stale_at = Some(now.saturating_add(QUOTE_TIMEOUT_US));
        }
        if !s.input.subscribed {
            s.input.subscribed = true;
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
        s.input.barrier = s.input.mailbox.sequence;
        self.wake_by(&mut s, now);
        true
    }

    pub fn pause(&self, pause: bool) -> Result<()> {
        let mut s = self.state.lock().unwrap();
        if !s.live() {
            return Err(Error::unavailable("常驻实例已退出"));
        }
        if s.input.paused == pause {
            return Ok(());
        }
        self.revoke(&mut s);
        s.input.paused = pause;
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

    pub fn poll(&self, next: &mut Option<i64>) -> bool {
        let mut s = self.state.lock().unwrap();
        if let Some(at) = self.update_timers(&mut s, self.clock.time_us()) {
            *next = Some(next.map_or(at, |n| n.min(at)));
        }
        let ready = s.input.mailbox.depth() != 0;
        s.claim(ready)
    }

    fn update_timers(&self, s: &mut State, now: i64) -> Option<i64> {
        if !s.live() {
            return None;
        }
        if s.input.wake_at.is_some_and(|t| now < t) {
            return s.input.wake_at;
        }
        let mut next = s.input.callback_until;
        if next.is_some_and(|d| d <= now) {
            self.retire(s, Some("常驻插件超时，已撤回权限".into()));
            return None;
        }
        if !s.synchronized() {
            s.input.wake_at = next;
            return next;
        }
        let mut expired = Vec::new();
        for (k, q) in &s.input.contracts {
            if let Some(end) = q.stale_at {
                if end <= now {
                    expired.push(k.clone());
                } else {
                    next = Some(next.map_or(end, |n| n.min(end)));
                }
            }
        }
        for symbol in expired {
            if let Some(end) = self.expire_quote(s, &symbol, now) {
                next = Some(next.map_or(end, |n| n.min(end)));
            }
        }
        s.input.wake_at = self.next_timers(s, now, next);
        s.input.wake_at
    }
}
