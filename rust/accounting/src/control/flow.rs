//! 账户持有队列及绝对计数。上下文只持有配置和本次落库的审计增量。
use super::*;
use crate::resident::{invalid, LedgerResult};
use chrono::{DateTime, Timelike, Utc};
use chrono_tz::Tz;

pub type Ticket = (i64, u64);
pub type Operation = (i64, Rules, Option<Rules>, Option<i64>, Vec<String>);
pub type Groups = BTreeMap<String, (Rules, Vec<String>)>;
pub type Policy = (
    String,
    Operations,
    BTreeMap<String, Rules>,
    BTreeMap<String, BTreeSet<String>>,
);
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
    pub deltas: Deltas,
    warned: BTreeSet<(String, String)>,
    pub source: String,
    pub events: BTreeMap<usize, AuditRow>,
    pub sequence: usize,
    pins: BTreeMap<usize, usize>,
    pub expired: Vec<usize>,
    issued: BTreeMap<usize, Option<f64>>,
}

impl ControlSession {
    pub fn from_policy(policy: Policy, source: String) -> LedgerResult<Self> {
        let (zone, mut operations, limits, memberships) = policy;
        let timezone = zone.parse().map_err(|_| invalid("流控时区无效"))?;
        for (op, groups) in memberships {
            operations
                .entry(op)
                .or_insert_with(|| (100, [None; 3], None, None, Vec::new()))
                .4 = groups.into_iter().collect();
        }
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
            pins: Default::default(),
            expired: Vec::new(),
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
        if receipt.3.is_none() && matches!(receipt.0 .2.as_str(), "place_order" | "cancel_order") {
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
    pub fn outcome(&mut self, index: usize, value: String) {
        self.issued.remove(&index);
        let Some(row) = self.events.get_mut(&index) else {
            return;
        };
        if !matches!(row.2.as_str(), "broker_rejected" | "broker_sync_rejected") {
            row.2 = value;
        }
        self.expire(index);
    }
    pub fn diagnostic((receipt, _, outcome, _): &AuditRow) -> bool {
        !receipt.2.is_empty()
            || receipt.3.is_some()
            || receipt.4.is_some()
            || matches!(
                outcome.as_str(),
                "broker_rejected" | "broker_sync_rejected" | "downstream_error"
            )
    }
    fn expire(&mut self, index: usize) {
        if index < self.sequence.saturating_sub(100)
            && !self.pins.contains_key(&index)
            && self
                .events
                .get(&index)
                .is_some_and(|row| row.2 != "pending" && !Self::diagnostic(row))
        {
            self.events.remove(&index);
            self.expired.push(index);
        }
    }
    pub fn pin(&mut self, index: usize, active: bool) {
        if active {
            *self.pins.entry(index).or_default() += 1;
        } else if let Some(n) = self.pins.get_mut(&index) {
            *n -= 1;
            if *n == 0 {
                self.pins.remove(&index);
                self.expire(index);
            }
        }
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
            return Err(invalid("流控不得跨账户或渠道复用"));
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
    pub fn feedback(&mut self, kind: &str, now: i64, deadline: Option<i64>) -> LedgerResult<()> {
        let (op, cooldown) = match kind {
            "ctp_second" => ("ctp_td_global", 1000),
            "request_limit" => ("*", 60_000),
            "ban" => ("*", 1_200_000),
            _ => return Err(invalid("未知柜台限流回报")),
        };
        let until = deadline.filter(|t| *t > now).unwrap_or(now + cooldown);
        let op = op.to_owned();
        let at = self.restricted.entry(op).or_default();
        *at = (*at).max(until);
        Ok(())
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
        let members = [op.to_owned()];
        let mut scopes = Vec::new();
        if let Some((_, account, local, _, groups)) = usage.operations.get(op) {
            scopes.push(Scope {
                name: "account",
                key: op,
                symbol: None,
                members: &members,
                rules: *account,
            });
            if let (Some(symbol), Some(rules)) = (symbol, local) {
                scopes.push(Scope {
                    name: "symbol",
                    key: op,
                    symbol: Some(symbol),
                    members: &members,
                    rules: *rules,
                });
            }
            for group in groups {
                if let Some((rules, ops)) = usage.groups.get(group) {
                    scopes.push(Scope {
                        name: "group",
                        key: group,
                        symbol: None,
                        members: ops,
                        rules: *rules,
                    });
                }
            }
        }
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
                self.restricted
                    .get("ctp_td_global")
                    .filter(|_| self.identity.as_ref().is_some_and(|id| id.1 == "ctp")),
            )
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
        if let Some(policy) = session.operations.get(op) {
            let mut intervals = Vec::new();
            intervals.push((vec![op.clone()], None, policy.1[2]));
            if let (Some(s), Some(rules)) = (symbol, policy.2) {
                intervals.push((vec![op.clone()], Some(s.as_str()), rules[2]));
            }
            for group in &policy.4 {
                if let Some((rules, ops)) = session.groups.get(group) {
                    intervals.push((ops.clone(), None, rules[2]));
                }
            }
            for (ops, sym, rule) in intervals {
                if let Some((interval, _)) = rule {
                    if self
                        .last(&ops, sym)
                        .is_some_and(|t| t > receipt.1 && ms - t < interval)
                    {
                        return Err(invalid("已有更新的发送占用，最小发送间隔未满足"));
                    }
                }
            }
            if policy.2.is_some() && symbol.is_some() {
                self.last.insert((symbol.clone(), op.clone()), ms);
            }
        }
        self.last.insert((None, op.clone()), ms);
        // 放行后仍可能本地拒绝。仅在执行器最终确认时累计一次，与额度桶分开。
        let metric = match op.as_str() {
            "place_order" => "order_calls",
            "cancel_order" => "cancel_calls",
            _ => return Ok(()),
        };
        let key = (w.0, None, "day".to_owned(), w.1, metric.to_owned());
        *self.counts.entry(key.clone()).or_default() += 1;
        let source = session.events[&index].1.clone();
        let delta = session.deltas.entry((key, source)).or_default();
        delta.0 += 1;
        delta.1 = ms;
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
        let mut hit = self.evaluate(usage, op, symbol.as_deref(), w);
        // CTP 公开撤单及前置请求分别记账，先预判前置是否可发，避免提前占用撤单额度。
        if op == "cancel_order" && self.identity.as_ref().is_some_and(|id| id.1 == "ctp") {
            if let Some(native) = self.evaluate(usage, "cancel_order_ctp", symbol.as_deref(), w) {
                if hit
                    .as_ref()
                    .is_none_or(|h| !h.2 .3 && (native.2 .3 || native.2 .4 > h.2 .4))
                {
                    hit = Some(native)
                }
            }
        }
        if let Some(h) = hit.as_ref().filter(|h| !h.2 .3) {
            let delay = h.2 .4;
            let entry = self.queue.get_mut(&key).unwrap();
            if !entry
                .hits
                .iter()
                .any(|(_, old)| old.0 == h.0 && old.1 == h.1 && old.2 .0 == h.2 .0)
            {
                entry.hits.push((w.3, h.clone()));
            }
            self.schedule(key.0, key.1, w.3, Some(delay));
            return Ok(Admission::Wait(Some(delay)));
        }
        // 交给渠道线程时仍留在队首，只有实际领取时才计数。
        if preview && hit.is_none() {
            return Ok(Admission::Ready);
        }
        let entry = self.queue.remove(&key).unwrap();
        let (_, _, op, symbol, _) = &entry.request;
        if hit.is_none() {
            let local = symbol
                .clone()
                .filter(|_| usage.operations.get(op).is_some_and(|o| o.2.is_some()));
            self.change(w, op, local, source, &mut usage.deltas);
        }
        let warning = if hit.is_none() {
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

use crate::resident::Resident;
pub enum Progress {
    Wait(Option<f64>),
    Complete(usize, Option<Hit>),
    Timeout,
}

impl Resident {
    pub fn control(&self, id: &str) -> LedgerResult<&ControlSession> {
        self.controls
            .get(id)
            .ok_or_else(|| invalid("流控会话已结束"))
    }
    pub fn enqueue_operation(
        &mut self,
        id: &str,
        command: Option<u64>,
        op: &str,
        symbol: Option<&str>,
        order: Option<&str>,
        ms: i64,
        deadline: Option<f64>,
    ) -> LedgerResult<Ticket> {
        let key = if let Some(ticket) = command {
            self.operation_key(id, ticket, order)?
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
                let blocked = receipt.3.clone();
                let index = session.record(receipt, source, order.map(str::to_owned), deadline);
                Ok(Progress::Complete(index, blocked))
            }
        }
    }
}

#[test]
fn broker_cooldown_invalidates_a_handoff_before_send() {
    let mut book = Resident::new(None);
    let policy = (
        "UTC".into(),
        Operations::new(),
        BTreeMap::new(),
        BTreeMap::new(),
    );
    let session = ControlSession::from_policy(policy, "algorithm".into()).unwrap();
    book.controls.insert("run".into(), session);
    let ticket = book
        .enqueue_operation("run", None, "place_order", Some("A"), None, 100, None)
        .unwrap();
    let result = book
        .progress_operation("run", ticket, "algorithm", None, 100, 0.)
        .unwrap();
    assert!(matches!(result, Progress::Complete(0, None)));

    book.quota
        .feedback("request_limit", 101, Some(200))
        .unwrap();
    let session = book.controls.get_mut("run").unwrap();
    assert!(book.quota.confirm(session, 0, 102, 0.002).is_err());
    assert!(book.quota.confirm(session, 0, 201, 0.101).is_err());
    assert_eq!(session.events.len(), 1);
}
