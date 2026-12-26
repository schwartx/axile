//! 账户持有队列及绝对计数。上下文只持有配置和本次落库的审计增量。
use super::*;
use crate::resident::{invalid, runtime, LedgerResult};
use chrono::{DateTime, Timelike, Utc};
use chrono_tz::Tz;

fn requires_authorization(op: &str) -> bool {
    matches!(
        op,
        "place_order" | "cancel_order" | "option_exercise" | "option_abandon" | "option_self_close"
    )
}

pub type Ticket = (i64, u64);
pub type Operation = (i64, Rules, Option<Rules>, Option<i64>, Vec<String>);
pub type Groups = BTreeMap<String, (Rules, Vec<String>)>;
pub type Policy = (String, Operations, BTreeMap<String, Rules>);
pub type Operations = BTreeMap<String, Operation>;
pub type Warning = (i64, i64, i64, i64);
pub type Receipt = (Request, i64, Vec<(i64, Hit)>, Option<Hit>, Option<Warning>);
pub type QueueRow = (Request, Option<(i64, Hit)>);

// A gate is shared by the operations subject to the same limit. Only
// the oldest eligible ticket at the best priority can leave an open gate.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum GateKey {
    Account(String),
    Symbol(String, String),
    Group(String),
}

impl GateKey {
    fn new(scope: &str, key: &str, symbol: Option<&str>) -> Self {
        match scope {
            "symbol" => Self::Symbol(key.into(), symbol.unwrap().into()),
            "group" => Self::Group(key.into()),
            _ => Self::Account(key.into()),
        }
    }
}

#[derive(Default, Clone, Copy, PartialEq)]
enum State {
    #[default]
    Open,
    Until(i64),
    Held(Ticket),
}

#[derive(Default)]
pub(super) struct Gate {
    state: State,
    hit: Option<Hit>,
    queue: BTreeSet<Ticket>,
}

pub(super) struct Entry {
    owner: String,
    request: Request,
    deadline: Option<f64>,
    hits: Vec<(i64, Hit)>,
    parked: Option<GateKey>,
    window: String,
}

impl Entry {
    fn remember(&mut self, now: i64, h: &Hit) {
        if !self
            .hits
            .iter()
            .any(|(_, old)| old.0 == h.0 && old.1 == h.1 && old.2 .0 == h.2 .0)
        {
            self.hits.push((now, h.clone()));
        }
    }

    fn trace(&self, now: i64, hit: Option<&Hit>, delay: Option<i64>, pending: bool) {
        let (ticket, _, op, symbol, queued) = &self.request;
        if let Some((scope, key, (rule, limit, used, block, wait))) = hit {
            crate::decision::emit(crate::decision::Decision::Rule {
                ticket: *ticket,
                scope,
                key,
                rule,
                used: *used,
                limit: *limit,
                block: *block,
                wait: *wait,
            });
        }
        crate::decision::emit(crate::decision::Decision::Admission {
            ticket: *ticket,
            op,
            symbol: symbol.as_deref().unwrap_or_default(),
            blocked: hit.is_some_and(|h| h.2 .3),
            delay,
            elapsed: now.saturating_sub(*queued).max(0),
            pending,
        });
    }
}

pub type AuditRow = (Receipt, String, String, Option<String>);
pub struct ControlSession {
    pub timezone: Tz,
    pub operations: Operations,
    pub groups: Groups,
    deltas: Deltas,
    warned: BTreeSet<(String, String)>,
    pub source: String,
    pub events: BTreeMap<usize, AuditRow>,
    pub sequence: usize,
    issued: BTreeMap<usize, Option<f64>>,
}

impl ControlSession {
    pub fn from_policy(policy: Policy, source: String) -> LedgerResult<Self> {
        let (zone, operations, limits) = policy;
        let timezone = zone.parse().map_err(|_| invalid("流控时区无效"))?;
        let mut groups: Groups = limits
            .into_iter()
            .map(|(key, rules)| (key, (rules, Vec::new())))
            .collect();
        for (op, policy) in &operations {
            for key in &policy.4 {
                if let Some(group) = groups.get_mut(key) {
                    group.1.push(op.clone());
                }
            }
        }
        Ok(Self {
            timezone,
            operations,
            groups,
            deltas: Default::default(),
            warned: Default::default(),
            source,
            events: BTreeMap::new(),
            sequence: 0,
            issued: Default::default(),
        })
    }
    pub fn record(
        &mut self,
        receipt: Receipt,
        source: &str,
        order: Option<String>,
        deadline: Option<f64>,
    ) -> usize {
        let index = self.sequence;
        self.sequence += 1;
        let outcome = if receipt.3.is_some() {
            "policy_blocked"
        } else {
            "pending"
        };
        if receipt.3.is_none() && requires_authorization(&receipt.0 .2) {
            self.issued.insert(index, deadline);
        }
        self.events
            .insert(index, (receipt, source.into(), outcome.into(), order));
        if index >= 100 {
            self.expire(index - 100);
        }
        index
    }
    pub fn interrupt(&mut self) {
        self.issued.clear();
    }
    pub fn outcome(
        &mut self,
        index: usize,
        failed: bool,
        order: Option<String>,
    ) -> LedgerResult<()> {
        self.issued.remove(&index);
        let Some(row) = self.events.get_mut(&index) else {
            return match order {
                Some(_) => Err(runtime("流控记录已过期")),
                None => Ok(()),
            };
        };
        let ((request, ..), _, outcome, _) = &mut *row;
        *outcome = match (failed, request.2.as_str()) {
            (true, _) => "downstream_error",
            (_, op) if requires_authorization(op) => "submitted",
            (_, "query_order" | "query_trades" | "query_positions" | "query_account") => "fetched",
            _ => "accepted",
        }
        .into();
        if order.is_some() {
            row.3 = order;
        }
        self.expire(index);
        Ok(())
    }
    pub fn diagnostic((receipt, _, outcome, _): &AuditRow) -> bool {
        !receipt.2.is_empty()
            || receipt.3.is_some()
            || receipt.4.is_some()
            || outcome == "downstream_error"
    }
    fn expire(&mut self, index: usize) {
        if index < self.sequence.saturating_sub(100)
            && self
                .events
                .get(&index)
                .is_some_and(|row| row.2 != "pending" && !Self::diagnostic(row))
        {
            self.events.remove(&index);
        }
    }
    pub fn deltas(
        &self,
        index: Option<usize>,
    ) -> LedgerResult<Vec<((Bucket, String), (i64, i64))>> {
        let Some(i) = index else {
            return Ok(self
                .deltas
                .iter()
                .map(|(key, n)| (key.clone(), *n))
                .collect());
        };
        let (receipt, source, _, _) = self
            .events
            .get(&i)
            .ok_or_else(|| runtime("流控记录已过期"))?;
        let (_, _, op, symbol, _) = &receipt.0;
        let w = self.window(receipt.1)?;
        let mut rows = Vec::new();
        for local in std::iter::once(None).chain(symbol.as_deref().map(Some)) {
            for bucket in buckets(&w, op, local) {
                let key = (bucket, source.clone());
                if let Some(count) = self.deltas.get(&key) {
                    rows.push((key, *count));
                }
            }
        }
        Ok(rows)
    }
    fn scopes<'a>(&'a self, op: &str, symbol: Option<&'a str>) -> Vec<Scope<'a>> {
        let Some((op, (_, account, local, _, groups))) = self.operations.get_key_value(op) else {
            return Vec::new();
        };
        let members = std::slice::from_ref(op);
        let mut scopes = vec![Scope {
            name: "account",
            key: op,
            symbol: None,
            members,
            rules: *account,
        }];
        if let (Some(symbol), Some(rules)) = (symbol, local) {
            scopes.push(Scope {
                name: "symbol",
                key: op,
                symbol: Some(symbol),
                members,
                rules: *rules,
            });
        }
        for group in groups {
            if let Some((rules, ops)) = self.groups.get(group) {
                scopes.push(Scope {
                    name: "group",
                    key: group,
                    symbol: None,
                    members: ops,
                    rules: *rules,
                });
            }
        }
        scopes
    }
    pub fn groups_for(&self, op: &str) -> Vec<String> {
        self.operations
            .get(op)
            .map(|v| v.4.clone())
            .unwrap_or_default()
    }
    pub fn control_timestamp(&self, ms: i64) -> LedgerResult<(String, String)> {
        let dt = DateTime::<Utc>::from_timestamp_millis(ms)
            .ok_or_else(|| invalid("额度时间无效"))?
            .with_timezone(&self.timezone);
        let format = if dt.timestamp_subsec_millis() == 0 {
            chrono::SecondsFormat::Secs
        } else {
            chrono::SecondsFormat::Micros
        };
        Ok((
            dt.date_naive().to_string(),
            dt.to_rfc3339_opts(format, false),
        ))
    }
    pub fn window(&self, ms: i64) -> LedgerResult<Window> {
        Self::window_at(self.timezone, ms)
    }
    pub fn window_at(timezone: Tz, ms: i64) -> LedgerResult<Window> {
        let dt = DateTime::<Utc>::from_timestamp_millis(ms)
            .ok_or_else(|| invalid("额度时间无效"))?
            .with_timezone(&timezone);
        let date = dt.date_naive().to_string();
        let minute = dt.format("%Y-%m-%dT%H:%M:00").to_string();
        let wall = i64::from(dt.num_seconds_from_midnight()) * 1000
            + i64::from(dt.timestamp_subsec_millis());
        Ok((date.clone(), format!("{date}T00:00:00"), minute, ms, wall))
    }
    fn warning(&mut self, quota: &Quota, op: &str, w: &Window) -> Option<Warning> {
        if !matches!(op, "place_order" | "cancel_order") {
            return None;
        }
        let policy = self.operations.get(op)?;
        let (limit, _) = policy.1[0]?;
        let percent = policy.3?;
        let threshold = (limit * percent + 99) / 100;
        let used = quota.count(&[op.to_owned()], None, &w.0, "day", &w.1);
        (limit > 0 && used >= threshold && self.warned.insert((w.0.clone(), op.to_owned())))
            .then_some((used, limit, percent, threshold))
    }
}

pub(crate) enum Admission {
    Reserved,
    Waiting,
    Blocked(Receipt),
}

impl Quota {
    pub fn bind(&mut self, id: (String, String)) -> LedgerResult<()> {
        if self.identity.as_ref().is_some_and(|v| *v != id) {
            return Err(invalid("流控不得跨账户或交易接口复用"));
        }
        self.identity = Some(id);
        Ok(())
    }

    pub(crate) fn request(
        &mut self,
        id: &str,
        usage: &ControlSession,
        op: String,
        symbol: Option<String>,
        now: i64,
        deadline: Option<f64>,
    ) -> Ticket {
        let priority = usage.operations.get(&op).map_or(100, |o| o.0);
        self.serial += 1;
        let key = (priority, self.serial);
        self.queue.insert(
            key,
            Entry {
                owner: id.into(),
                request: (key.1, priority, op, symbol, now),
                deadline,
                hits: Vec::new(),
                parked: None,
                window: String::new(),
            },
        );
        self.ready.insert(key);
        key
    }
    pub fn waiting_len(&self) -> usize {
        self.queue.len()
    }

    pub fn waiting(&self) -> Vec<QueueRow> {
        self.queue
            .values()
            .map(|e| (e.request.clone(), e.hits.last().cloned()))
            .collect()
    }

    // An open gate keeps its followers parked until the head has either
    // reserved the resource, moved to another gate or been cancelled.
    fn set_gate(&mut self, name: GateKey, state: State) {
        let gate = self.gates.entry(name.clone()).or_default();
        if let State::Until(at) = gate.state {
            self.timers.remove(&(at, name.clone()));
        }
        gate.state = state;
        if !matches!(state, State::Until(_)) {
            gate.hit = None;
        }
        if let State::Until(at) = state {
            self.timers.insert((at, name.clone()));
        }
        if let Some(first) = gate.queue.first() {
            if state == State::Open {
                self.ready.insert(*first);
            } else {
                self.ready.remove(first);
            }
        } else if state == State::Open {
            self.gates.remove(&name);
        }
    }

    fn detach(&mut self, key: Ticket) {
        self.ready.remove(&key);
        let Some(name) = self.queue.get_mut(&key).and_then(|e| e.parked.take()) else {
            return;
        };
        let gate = self.gates.get_mut(&name).unwrap();
        // 定时等待由队首负责。队首离开时让下一位接管定时器。
        let transfer = matches!(gate.state, State::Until(_)) && gate.queue.first() == Some(&key);
        gate.queue.remove(&key);
        if gate.state == State::Open || transfer {
            self.set_gate(name, State::Open);
        }
    }
    fn park(&mut self, key: Ticket, name: GateKey, state: State, now: i64, hit: Option<&Hit>) {
        self.detach(key);
        let entry = self.queue.get_mut(&key).unwrap();
        if let Some(h) = hit {
            entry.remember(now, h);
        }
        let delay = if let State::Until(at) = state {
            Some(at - now)
        } else {
            None
        };
        entry.trace(now, hit, delay, matches!(state, State::Held(_)));
        entry.parked = Some(name.clone());
        self.set_gate(name.clone(), state);
        let gate = self.gates.get_mut(&name).unwrap();
        gate.hit = hit.cloned();
        gate.queue.insert(key);
    }
    pub(crate) fn head(&mut self, now: i64) -> Option<Ticket> {
        while let Some((at, name)) = self.timers.first() {
            if *at > now {
                break;
            }
            self.set_gate(name.clone(), State::Open);
        }
        self.ready.first().copied()
    }
    pub fn next(&mut self, now: i64) -> Option<u64> {
        self.head(now).map(|k| k.1)
    }
    pub(crate) fn contains(&self, key: Ticket) -> bool {
        self.queue.contains_key(&key)
    }
    pub(crate) fn timer(&self) -> Option<i64> {
        self.timers.first().map(|(at, _)| *at)
    }
    fn wake_at(&self, key: Ticket) -> Option<i64> {
        let gate = self.gates.get(self.queue.get(&key)?.parked.as_ref()?)?;
        match gate.state {
            State::Until(at) if gate.queue.first() == Some(&key) => Some(at),
            _ => None,
        }
    }
    pub fn release(&mut self, key: Ticket, now: i64) -> Option<u64> {
        self.detach(key);
        self.queue.remove(&key);
        if self.reservations.remove(&key).is_some() {
            self.unlock(key, false);
        }
        self.next(now)
    }
    fn unlock(&mut self, key: Ticket, keep_interval: bool) {
        let Some(mut gates) = self.held.remove(&key) else {
            return;
        };
        gates.retain(|(name, interval)| {
            if keep_interval && *interval {
                return true;
            }
            debug_assert!(matches!(self.gates[name].state,State::Held(k) if k==key));
            self.set_gate(name.clone(), State::Open);
            false
        });
        if !gates.is_empty() {
            self.held.insert(key, gates);
        }
    }
    pub fn restricted_until(&self, now: i64) -> Option<i64> {
        self.restricted.get("*").copied().filter(|t| *t > now)
    }
    pub fn feedback(&mut self, scope: &str, until: i64) -> i64 {
        let at = self.restricted.entry(scope.to_owned()).or_default();
        *at = (*at).max(until);
        *at
    }
    pub fn evaluate(
        &self,
        usage: &ControlSession,
        op: &str,
        symbol: Option<&str>,
        w: &Window,
    ) -> Option<Hit> {
        self.evaluate_scopes(usage, op, usage.scopes(op, symbol), w)
    }
    fn evaluate_scopes(
        &self,
        usage: &ControlSession,
        op: &str,
        scopes: Vec<Scope<'_>>,
        w: &Window,
    ) -> Option<Hit> {
        let hit = self.decide(scopes.into_iter(), w);
        let delay = self.cooldown(usage, op, w.3);
        if delay > 0 && hit.as_ref().is_none_or(|h| !h.2 .3 && h.2 .4 < delay) {
            return Some(("account", op.to_owned(), ("broker", delay, 0, false, delay)));
        }
        hit
    }
    pub fn cooldown(&self, usage: &ControlSession, op: &str, now: i64) -> i64 {
        self.restricted
            .get("*")
            .into_iter()
            .chain(
                usage
                    .operations
                    .get(op)
                    .into_iter()
                    .flat_map(|v| v.4.iter())
                    .filter_map(|g| self.restricted.get(g)),
            )
            .max()
            .map_or(0, |t| *t - now)
    }
    pub fn confirm(
        &mut self,
        session: &mut ControlSession,
        index: usize,
        ms: i64,
        now: f64,
    ) -> LedgerResult<()> {
        let deadline = session
            .issued
            .remove(&index)
            .ok_or_else(|| invalid("发送许可已消费或已失效"))?;
        // Confirmation and gate release both happen under the risk lock.
        self.finish_permit(session, index);
        if deadline.is_some_and(|t| now >= t) {
            return Err(invalid("发送授权已超过截止时间"));
        }
        let (receipt, _, _, _) = &session.events[&index];
        let (_, _, op, symbol, _) = &receipt.0;
        if self.cooldown(session, op, ms) > 0 {
            return Err(invalid("柜台限流已生效，禁止发送"));
        }
        let w = session.window(ms)?;
        let issued = session.window(receipt.1)?;
        if w.2 != issued.2 {
            return Err(invalid("发送许可已跨越计数窗口"));
        }
        // 排队后发生的 SDK 调度延迟不能缩短下一次实际发送间隔。
        let scopes = session.scopes(op, symbol.as_deref());
        for scope in &scopes {
            if let Some((interval, _)) = scope.rules[2] {
                if self
                    .last(scope.members, scope.symbol)
                    .is_some_and(|t| t > receipt.1 && ms - t < interval)
                {
                    return Err(invalid("已有更新的发送占用，最小发送间隔未满足"));
                }
            }
        }
        if scopes.iter().any(|scope| scope.symbol.is_some()) {
            self.last.insert((symbol.clone(), op.clone()), ms);
        }
        self.last.insert((None, op.clone()), ms);
        Ok(())
    }
    pub fn finish_permit(&mut self, session: &ControlSession, index: usize) {
        if let Some((receipt, ..)) = session.events.get(&index) {
            self.unlock((receipt.0 .1, receipt.0 .0), false);
        }
    }

    fn block(&mut self, key: Ticket, ms: i64, hit: Hit) -> Admission {
        self.detach(key);
        let e = self.queue.remove(&key).unwrap();
        e.trace(ms, Some(&hit), None, false);
        Admission::Blocked((e.request, ms, e.hits, Some(hit), None))
    }

    pub(crate) fn reserve(
        &mut self,
        usage: &ControlSession,
        key: Ticket,
        w: &Window,
    ) -> LedgerResult<Admission> {
        if !self.queue.contains_key(&key) {
            return Err(invalid("流控请求已结束"));
        }
        if self.head(w.3) != Some(key) {
            return Ok(Admission::Waiting);
        }
        self.prune(w);
        let (_, _, op, symbol, _) = &self.queue[&key].request;
        let scopes = usage.scopes(op, symbol.as_deref());
        let mut gates = Vec::new();
        for scope in &scopes {
            if scope.rules.iter().all(Option::is_none) {
                continue;
            }
            let name = GateKey::new(scope.name, scope.key, scope.symbol);
            let state = self.gates.get(&name).map_or(State::Open, |g| g.state);
            if state != State::Open {
                if let State::Until(at) = state {
                    // 其他作用域的硬阻断不能被已有的定时等待掩盖。
                    if let Some(block) = scopes
                        .iter()
                        .filter(|s| {
                            s.rules.iter().flatten().any(|r| r.1)
                                || s.rules[1].is_some_and(|r| r.0 == 0)
                        })
                        .filter_map(|s| self.hit(s, w))
                        .find(|h| h.2 .3)
                    {
                        return Ok(self.block(key, w.3, block));
                    }
                    let mut hit = self.gates[&name].hit.clone();
                    if let Some(h) = &mut hit {
                        let (rule, limit, used, _, wait) = &mut h.2;
                        *wait = at - w.3;
                        match *rule {
                            "min_interval_ms" => *used = *limit - *wait,
                            "broker" => *limit = *wait,
                            _ => {}
                        }
                    }
                    self.park(key, name, state, w.3, hit.as_ref());
                } else {
                    self.park(key, name, state, w.3, None);
                }
                return Ok(Admission::Waiting);
            }
            let retain = requires_authorization(op) && scope.rules[2].is_some_and(|(ms, _)| ms > 0);
            gates.push((name, retain));
        }
        let hit = self.evaluate_scopes(usage, op, scopes, w);
        if let Some(h) = hit.as_ref().filter(|h| !h.2 .3) {
            let name = GateKey::new(h.0, &h.1, symbol.as_deref());
            self.park(key, name, State::Until(w.3 + h.2 .4), w.3, Some(h));
            return Ok(Admission::Waiting);
        }
        if let Some(h) = hit {
            return Ok(self.block(key, w.3, h));
        }
        self.detach(key);
        let mut e = self.queue.remove(&key).unwrap();
        for (name, _) in &gates {
            self.set_gate(name.clone(), State::Held(key));
        }
        self.held.insert(key, gates);
        e.window = w.2.clone();
        self.reservations.insert(key, e);
        Ok(Admission::Reserved)
    }

    // Claim a reservation exactly once. No second rule evaluation or queue.
    fn claim(
        &mut self,
        usage: &mut ControlSession,
        key: Ticket,
        w: &Window,
        source: &str,
        order: Option<&str>,
        now: f64,
    ) -> LedgerResult<usize> {
        let e = self
            .reservations
            .get(&key)
            .ok_or_else(|| invalid("额度预留已失效"))?;
        if e.deadline.is_some_and(|t| now >= t)
            || e.window != w.2
            || self.cooldown(usage, &e.request.2, w.3) > 0
        {
            self.release(key, w.3);
            return Err(invalid("额度预留已超时、跨计数窗口或被柜台限流"));
        }
        let e = self.reservations.remove(&key).unwrap();
        self.unlock(key, true);
        let (_, _, op, symbol, _) = &e.request;
        let local = symbol
            .clone()
            .filter(|_| usage.operations.get(op).is_some_and(|o| o.2.is_some()));
        self.change(w, op, local, source, &mut usage.deltas);
        let warning = usage.warning(self, op, w);
        e.trace(w.3, None, None, false);
        let receipt = (e.request, w.3, e.hits, None, warning);
        Ok(usage.record(receipt, source, order.map(str::to_owned), e.deadline))
    }
}

#[derive(Default)]
pub struct Risk {
    pub quota: Quota,
    pub controls: BTreeMap<String, ControlSession>,
}

pub enum Progress {
    Wait(Option<f64>),
    Complete(usize),
    Timeout,
}

impl Risk {
    pub fn interrupt(&mut self) {
        self.quota.interrupt();
        for session in self.controls.values_mut() {
            session.interrupt();
        }
    }
    pub fn control(&self, id: &str) -> LedgerResult<&ControlSession> {
        self.controls
            .get(id)
            .ok_or_else(|| invalid("流控会话已结束"))
    }
    /// 等待队列由账户共享，命中信息使用各请求进入时的会话时区。
    pub fn waiting_session(&self, ticket: Ticket) -> LedgerResult<&ControlSession> {
        let entry = self
            .quota
            .queue
            .get(&ticket)
            .ok_or_else(|| invalid("流控请求已离开队列"))?;
        self.control(&entry.owner)
    }

    pub fn enqueue_operation(
        &mut self,
        id: &str,
        op: &str,
        symbol: Option<&str>,
        ms: i64,
        deadline: Option<f64>,
    ) -> LedgerResult<Ticket> {
        let session = self
            .controls
            .get(id)
            .ok_or_else(|| invalid("流控会话已结束"))?;
        Ok(self.quota.request(
            id,
            session,
            op.into(),
            symbol.map(str::to_owned),
            ms,
            deadline,
        ))
    }

    pub fn claim_operation(
        &mut self,
        id: &str,
        key: Ticket,
        op: &str,
        symbol: Option<&str>,
        source: &str,
        order: Option<&str>,
        ms: i64,
        now: f64,
    ) -> LedgerResult<usize> {
        let e = self
            .quota
            .reservations
            .get(&key)
            .ok_or_else(|| invalid("流控请求已中断"))?;
        if e.owner != id || e.request.2 != op || e.request.3.as_deref() != symbol {
            return Err(invalid("流控请求与命令不匹配"));
        }
        let session = self
            .controls
            .get_mut(id)
            .ok_or_else(|| invalid("流控会话已结束"))?;
        self.quota
            .claim(session, key, &session.window(ms)?, source, order, now)
    }

    pub fn progress_operation(
        &mut self,
        id: &str,
        key: Ticket,
        source: &str,
        order: Option<&str>,
        ms: i64,
        now: f64,
    ) -> LedgerResult<Progress> {
        let deadline = self
            .quota
            .queue
            .get(&key)
            .filter(|e| e.owner == id)
            .ok_or_else(|| invalid("流控请求已中断"))?
            .deadline;
        let left = deadline.map(|t| t - now);
        if left.is_some_and(|v| v <= 0.) {
            return Ok(Progress::Timeout);
        }
        let session = self
            .controls
            .get_mut(id)
            .ok_or_else(|| invalid("流控会话已结束"))?;
        let w = session.window(ms)?;
        match self.quota.reserve(session, key, &w)? {
            Admission::Waiting => {
                let delay = self.quota.wake_at(key).map(|at| (at - ms) as f64 / 1000.);
                Ok(Progress::Wait(match (delay, left) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    _ => delay.or(left),
                }))
            }
            Admission::Reserved => Ok(Progress::Complete(
                self.quota.claim(session, key, &w, source, order, now)?,
            )),
            Admission::Blocked(receipt) => Ok(Progress::Complete(session.record(
                receipt,
                source,
                order.map(str::to_owned),
                deadline,
            ))),
        }
    }
}

#[test]
fn blocked_send_releases_its_permit_without_stalling_independent_cancels() {
    let limits = [None, None, Some((10, false))];
    let ops = Operations::from([("place_order".into(), (100, limits, None, None, vec![]))]);
    let policy = ("UTC".into(), ops, BTreeMap::new());
    let mut usage = ControlSession::from_policy(policy, "algorithm".into()).unwrap();
    let mut flow = Quota::default();
    let w = usage.window(100).unwrap();
    let first = flow.request("run", &usage, "place_order".into(), None, 100, None);
    let next = flow.request("run", &usage, "place_order".into(), None, 100, None);
    let cancel = flow.request("run", &usage, "cancel_order".into(), None, 100, None);
    flow.reserve(&usage, first, &w).unwrap();
    let i = flow.claim(&mut usage, first, &w, "algo", None, 0.).unwrap();
    assert!(flow.claim(&mut usage, first, &w, "algo", None, 0.).is_err());
    flow.reserve(&usage, next, &w).unwrap();
    assert_eq!(flow.head(100), Some(cancel));
    flow.release(cancel, 100);
    assert_eq!(flow.head(120), None);
    flow.feedback("*", 200);
    assert!(flow.confirm(&mut usage, i, 120, 0.02).is_err());
    assert!(flow.confirm(&mut usage, i, 201, 0.101).is_err());
    assert_eq!(flow.head(201), Some(next));
    assert_eq!(usage.events.len(), 1);
}
