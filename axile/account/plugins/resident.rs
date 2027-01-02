//! One lock serializes lifecycle transitions, permission checks and delivery.
//! A callback may trade only in the epoch in which its input was accepted.
mod callback;
mod checkpoint;
use super::*;

pub(super) struct Callback {
    pub state: Mutex<State>,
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

pub(super) struct State {
    phase: Phase,
    fault: Option<String>,
    epoch: u64,
    inbox: Inbox<Delivery>,
    queued_timers: std::collections::BTreeSet<String>,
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

impl Inbox<Delivery> {
    // 回执可以跨多次回调继承原始信号。清理撤权记录时不能只看队头。
    fn oldest_signal(&self) -> (u64, i64) {
        self.queue
            .iter()
            .fold((u64::MAX, i64::MAX), |(seq, due), p| match &p.event {
                Event::Receipt { permit: r, .. } => {
                    (seq.min(r.sequence), due.min(r.due_us.unwrap_or(i64::MAX)))
                }
                _ => (seq.min(p.sequence), due),
            })
    }
}

impl State {
    fn discard_timers(&mut self, cancel: impl Fn(&str) -> bool) {
        self.inbox.queue.retain(|p| {
            if let Event::Timer { key, .. } = &p.event {
                if cancel(key) {
                    self.queued_timers.remove(key);
                    return false;
                }
            }
            true
        });
    }
}

impl Task<Callback, plugin::Adapter> {
    fn enqueue(&self, s: &mut State, event: Event, now: i64) {
        if !s.live() {
            return;
        }
        let inbox = &mut s.inbox;
        if inbox.queue.len() >= CAPACITY || inbox.sequence == u64::MAX {
            self.retire(s, Some("事件积压超限，需核对账本并从检查点重建".into()));
            return;
        }
        let first = inbox.push(Delivery {
            epoch: match &event {
                Event::Receipt { permit, .. } if permit.epoch != 0 => permit.epoch,
                _ => s.epoch,
            },
            sequence: inbox.sequence + 1,
            time_us: now,
            event,
        });
        if first {
            self.signal();
        }
    }
}

impl State {
    pub fn new(checkpoint: Checkpoint, api: &TradingApi, paused: bool) -> Self {
        let mut contracts = BTreeMap::<String, Contract>::new();
        if let Some(symbol) = api.contract() {
            contracts.entry(symbol.into()).or_default().subscribed = true;
        }
        Self {
            phase: Phase::Reconciling,
            fault: None,
            epoch: 1,
            queued_timers: Default::default(),
            inbox: Inbox {
                sequence: checkpoint.processed,
                ..Default::default()
            },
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
                permit.sequence > c.through && permit.due_us.is_none_or(|due| due > c.cutoff)
            })
            && self.phase == Phase::Running
            && self.checkpoint.processed >= self.barrier
            && (!opening || contract.is_some_and(|q| q.fresh(now)))
            && self.callback_until.is_none_or(|end| now < end)
    }
}

impl Task<Callback, plugin::Adapter> {
    // 推迟截止时间沿用旧唤醒。仅更早的任务需要打断账户时钟。
    fn wake_by(&self, s: &mut State, at: i64) {
        if s.wake_at.is_none_or(|next| at < next) {
            s.wake_at = Some(at);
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
            .contracts
            .get(symbol)
            .is_some_and(|c| c.subscribed)
    }

    pub fn withdraw(&self, symbol: &str, cutoff: i64) {
        let mut s = self.state.lock().unwrap();
        let seq = s.inbox.sequence;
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
        let seq = s.inbox.sequence;
        for key in symbols {
            if !add && !s.contracts.contains_key(&key) {
                continue;
            }
            let c = s.contracts.entry(key).or_default();
            if c.subscribed == add {
                continue;
            }
            c.subscribed = add;
            c.stale_at = add.then(|| now.saturating_add(QUOTE_TIMEOUT_US));
            if !add {
                c.revoke(seq, now);
                c.last = None;
                s.prune = true;
            }
        }
        if add {
            self.wake_by(&mut s, now.saturating_add(QUOTE_TIMEOUT_US));
        }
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
    pub fn live(&self) -> bool {
        self.state.lock().unwrap().live()
    }
    pub fn phase(&self) -> Phase {
        self.state.lock().unwrap().phase
    }
    pub fn health(&self) -> Health {
        let s = self.state.lock().unwrap();
        Health {
            generation: self.api.owner().instance.get(),
            phase: s.phase,
            depth: s.inbox.queue.len(),
            peak: s.inbox.peak,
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
        s.fault = fault;
        s.subscribed = false;
        s.contracts.clear();
        s.inbox.queue.clear();
        s.queued_timers.clear();
        self.dirty.notify_one();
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
    fn dispatch(self: Arc<Self>, plugin: Box<plugin::Adapter>) {
        let result = self.resume(plugin, |p| self.drive(p));
        let mut s = self.state.lock().unwrap();
        if let Err(e) = result {
            self.retire(&mut s, Some(e.message));
        } else if !s.inbox.queue.is_empty() {
            // 交还插件之前可能已收到下一帧，此时入队通知可能已被消费。
            self.wake.notify_one();
        }
    }

    // 正常休市不产生断流告警。下一次检查从复市开始计时，回放可能跨过整个休市段。
    fn expire_quote(&self, s: &mut State, symbol: &str, now: i64) -> Option<i64> {
        let q = s.contracts.get_mut(symbol)?;
        let due = q.stale_at?;
        if now < due {
            return Some(due);
        }
        q.stale_at = None;
        if self.schedule != MarketSchedule::Unrestricted {
            let point = crate::runtime::clock::local(now);
            let until = point + chrono::Duration::days(31);
            let next = self
                .schedule
                .next_window(symbol, point, until)
                .ok()
                .flatten();
            // 首帧等待从订阅或重连算起；如果当时正在休市，从开盘起算。
            let since = q.last_us.unwrap_or(due.saturating_sub(QUOTE_TIMEOUT_US));
            if next.is_none_or(|(start, ..)| start.timestamp_micros() > since) {
                if q.last_us.is_some() {
                    q.revoke(s.inbox.sequence, due.saturating_sub(1));
                    self.revoked.notify_waiters();
                }
                q.stale_at = next
                    .map(|(open, _, _)| open.timestamp_micros().saturating_add(QUOTE_TIMEOUT_US));
                return q.stale_at;
            }
        }
        if self.api.contract().is_none() {
            q.revoke(s.inbox.sequence, now);
            self.revoked.notify_waiters();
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
        if !s.live() || !s.subscribed || s.barrier == u64::MAX {
            return;
        }
        let Some(stream) = s.contracts.get_mut(symbol) else {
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
        let Some(stream) = s.contracts.get_mut(symbol) else {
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
        // Startup queries seed the authoritative snapshot. They cannot
        // replay this morning's fills as fresh signals on process restart.
        if s.barrier == u64::MAX {
            return;
        }
        match &event {
            Event::Position(Some(_)) if s.synchronized() => (),
            Event::Target { .. }
            | Event::Outcome { .. }
            | Event::Fill(_)
            | Event::Order(_)
            | Event::Receipt { .. } => (),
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
        s.discard_timers(|_| true);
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
        s.barrier = s.inbox.sequence;
        self.wake_by(&mut s, now);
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

    pub fn poll(self: Arc<Self>, next: &mut Option<i64>) -> Option<Job> {
        let mut s = self.state.lock().unwrap();
        if let Some(at) = self.update_timers(&mut s, self.clock.time_us()) {
            *next = Some(next.map_or(at, |n| n.min(at)));
        }
        if s.inbox.queue.is_empty() {
            return None;
        }
        let plugin = self.take()?;
        drop(s);
        Some(Box::new(move || self.dispatch(plugin)))
    }

    fn update_timers(&self, s: &mut State, now: i64) -> Option<i64> {
        if !s.live() {
            return None;
        }
        if s.wake_at.is_some_and(|t| now < t) {
            return s.wake_at;
        }
        let mut next = s.callback_until;
        if next.is_some_and(|d| d <= now) {
            self.retire(s, Some("常驻插件超时，已撤回权限".into()));
            return None;
        }
        if !s.synchronized() {
            s.wake_at = next;
            return next;
        }
        let mut expired = Vec::new();
        for (k, q) in &s.contracts {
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
        s.wake_at = self.next_timers(s, now, next);
        s.wake_at
    }
}
