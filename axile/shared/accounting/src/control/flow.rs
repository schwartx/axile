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

#[derive(Clone)]
pub(super) struct Entry {
    pub(super) request: Request,
    pub(super) due: i64,
    pub(super) deadline: Option<f64>,
    pub(super) hits: Vec<(i64, Hit)>,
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
    // 已领到许可的报撤尚未送出，同一范围的下一笔最早也要再等一个发送间隔。
    fn pending_interval(&self, op: &str, symbol: Option<&str>) -> Option<i64> {
        if self.issued.is_empty() || !requires_authorization(op) {
            return None;
        }
        self.scopes(op, symbol)
            .into_iter()
            .filter_map(|scope| {
                let (ms, _) = scope.rules[2]?;
                let pending = self.issued.keys().any(|i| {
                    let (receipt, ..) = &self.events[i];
                    let (_, _, prior, target, _) = &receipt.0;
                    scope.members.contains(prior)
                        && (scope.symbol.is_none() || scope.symbol == target.as_deref())
                });
                (pending && ms > 0).then_some(ms)
            })
            .max()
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

pub enum Admission {
    Ready,
    Wait(Option<i64>),
    Done(Receipt),
}

impl Quota {
    pub fn bind(&mut self, id: (String, String)) -> LedgerResult<()> {
        if self.identity.as_ref().is_some_and(|v| *v != id) {
            return Err(invalid("流控不得跨账户或交易接口复用"));
        }
        self.identity = Some(id);
        Ok(())
    }
    pub fn request(
        &mut self,
        usage: &ControlSession,
        op: String,
        symbol: Option<String>,
        now: i64,
    ) -> Ticket {
        let priority = usage.operations.get(&op).map_or(100, |o| o.0);
        (priority, self.enqueue(priority, op, symbol, now))
    }
    pub fn waiting(&self) -> Vec<QueueRow> {
        self.queue
            .values()
            .map(|e| (e.request.clone(), e.hits.last().cloned()))
            .collect()
    }
    pub fn restricted_until(&self, now: i64) -> Option<i64> {
        self.restricted.get("*").copied().filter(|t| *t > now)
    }
    pub fn feedback(&mut self, scope: &str, until: i64) -> i64 {
        let at = self.restricted.entry(scope.to_owned()).or_default();
        *at = (*at).max(until);
        *at
    }
    pub fn release(&mut self, key: Ticket, now: i64) -> Option<u64> {
        self.schedule(key.0, key.1, now, None)
    }
    pub fn next(&self, now: i64) -> Option<u64> {
        self.head(now)
    }
    pub fn evaluate(
        &self,
        usage: &ControlSession,
        op: &str,
        symbol: Option<&str>,
        w: &Window,
    ) -> Option<Hit> {
        let hit = self.decide(usage.scopes(op, symbol).into_iter(), w);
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
    pub fn attach(
        &mut self,
        key: Ticket,
        op: &str,
        symbol: Option<&str>,
        deadline: Option<f64>,
    ) -> LedgerResult<()> {
        let e = self
            .queue
            .get_mut(&key)
            .ok_or_else(|| invalid("流控请求已中断"))?;
        if e.request.2 != op || e.request.3.as_deref() != symbol {
            return Err(invalid("流控请求与命令不匹配"));
        }
        e.deadline = deadline;
        Ok(())
    }
    pub fn poll(
        &mut self,
        usage: &mut ControlSession,
        key: Ticket,
        w: &Window,
        source: &str,
        preview: bool,
    ) -> LedgerResult<Admission> {
        self.prune(w);
        if !self.queue.contains_key(&key) {
            return Err(invalid("流控请求已结束"));
        }
        if !self.turn(key.0, key.1, w.3) {
            return Ok(Admission::Wait(None));
        }
        let (_, _, op, symbol, _) = &self.queue[&key].request;
        let hit = self.evaluate(usage, op, symbol.as_deref(), w);
        let wait = match &hit {
            None => usage.pending_interval(op, symbol.as_deref()),
            Some(h) if h.2 .3 => None,
            Some(h) => {
                let entry = self.queue.get_mut(&key).unwrap();
                if !entry
                    .hits
                    .iter()
                    .any(|(_, old)| old.0 == h.0 && old.1 == h.1 && old.2 .0 == h.2 .0)
                {
                    entry.hits.push((w.3, h.clone()));
                }
                Some(h.2 .4)
            }
        };
        if let Some(delay) = wait {
            self.schedule(key.0, key.1, w.3, Some(delay));
            return Ok(Admission::Wait(Some(delay)));
        }
        // 交给交易接口线程时仍留在队首，只有实际领取时才计数。
        if preview && hit.is_none() {
            return Ok(Admission::Ready);
        }
        let entry = self.queue.remove(&key).unwrap();
        let (_, _, op, symbol, _) = &entry.request;
        let warning = if hit.is_none() {
            let local = symbol
                .clone()
                .filter(|_| usage.operations.get(op).is_some_and(|o| o.2.is_some()));
            self.change(w, op, local, source, &mut usage.deltas);
            usage.warning(self, op, w)
        } else {
            None
        };
        Ok(Admission::Done((
            entry.request,
            w.3,
            entry.hits,
            hit,
            warning,
        )))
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
    pub fn enqueue_operation(
        &mut self,
        id: &str,
        reserved: Option<Ticket>,
        op: &str,
        symbol: Option<&str>,
        ms: i64,
        deadline: Option<f64>,
    ) -> LedgerResult<Ticket> {
        let key = if let Some(ticket) = reserved {
            ticket
        } else {
            let session = self
                .controls
                .get(id)
                .ok_or_else(|| invalid("流控会话已结束"))?;
            self.quota
                .request(session, op.into(), symbol.map(str::to_owned), ms)
        };
        self.quota.attach(key, op, symbol, deadline)?;
        Ok(key)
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
        let window = session.window(ms)?;
        match self.quota.poll(session, key, &window, source, false)? {
            Admission::Wait(delay) => {
                let delay = delay.map(|ms| ms as f64 / 1000.);
                Ok(Progress::Wait(match (delay, left) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    _ => delay.or(left),
                }))
            }
            Admission::Ready => unreachable!(),
            Admission::Done(receipt) => {
                let index = session.record(receipt, source, order.map(str::to_owned), deadline);
                Ok(Progress::Complete(index))
            }
        }
    }
}

#[test]
fn broker_cooldown_invalidates_a_handoff_before_send() {
    let mut book = Risk::default();
    let policy = ("UTC".into(), Operations::new(), BTreeMap::new());
    let session = ControlSession::from_policy(policy, "algorithm".into()).unwrap();
    book.controls.insert("run".into(), session);
    let ticket = book
        .enqueue_operation("run", None, "place_order", Some("A"), 100, None)
        .unwrap();
    let result = book
        .progress_operation("run", ticket, "algorithm", None, 100, 0.)
        .unwrap();
    assert!(matches!(result, Progress::Complete(0)));
    assert!(book.controls["run"].events[&0].0 .3.is_none());

    book.quota.feedback("*", 200);
    let session = book.controls.get_mut("run").unwrap();
    assert!(book.quota.confirm(session, 0, 102, 0.002).is_err());
    assert!(book.quota.confirm(session, 0, 201, 0.101).is_err());
    assert_eq!(session.events.len(), 1);
}
