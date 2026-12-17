//! 账户持有队列及绝对计数。上下文只持有配置和本次落库的审计增量。
use super::*;
use crate::resident::{invalid, LedgerResult};
use chrono::{DateTime, Timelike, Utc};
use chrono_tz::Tz;

pub type Ticket = (i64, u64);
pub type Operation = (i64, Rules, Option<Rules>, Option<i64>, Vec<String>);
pub type Groups = BTreeMap<String, (Rules, Vec<String>)>;
pub type Operations = BTreeMap<String, Operation>;
pub type Warning = (i64, i64, i64, i64);
pub type Receipt = (Request, i64, Vec<(i64, Hit)>, Option<Hit>, Option<Warning>);
pub type QueueRow = (Request, Option<(i64, Hit)>);

#[derive(Clone)]
pub(super) struct Entry {
    pub(super) request: Request,
    pub(super) due: i64,
    pub(super) hits: Vec<(i64, Hit)>,
}

pub struct Usage {
    pub timezone: Tz,
    pub operations: Operations,
    pub groups: Groups,
    pub deltas: Deltas,
    warned: BTreeSet<(String, String)>,
    pub denied: Vec<(Option<String>, Receipt)>,
}

impl Usage {
    pub fn new(timezone: Tz, operations: Operations, groups: Groups) -> Self {
        Self {
            timezone,
            operations,
            groups,
            deltas: Default::default(),
            warned: Default::default(),
            denied: Vec::new(),
        }
    }
    pub fn window(&self, ms: i64) -> LedgerResult<Window> {
        let dt = DateTime::<Utc>::from_timestamp_millis(ms)
            .ok_or_else(|| invalid("额度时间无效"))?
            .with_timezone(&self.timezone);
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
        usage: &Usage,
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
        usage: &Usage,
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
        let delay = self
            .restricted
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
            .map_or(0, |t| *t - w.3);
        if delay > 0 && hit.as_ref().is_none_or(|h| !h.2 .3 && h.2 .4 < delay) {
            return Some(("account", op.to_owned(), ("broker", delay, 0, false, delay)));
        }
        hit
    }
    pub fn resume(
        &mut self,
        usage: &mut Usage,
        key: Ticket,
        w: &Window,
        source: &str,
        remaining: Option<f64>,
    ) -> Result<(Option<Receipt>, Option<f64>), String> {
        if remaining.is_some_and(|t| t <= 0.) {
            return Err("等待账户流控额度超时".into());
        }
        match self
            .poll(usage, key, w, source)
            .map_err(|e| format!("{e:?}"))?
        {
            Admission::Done(receipt) => Ok((Some(receipt), None)),
            Admission::Wait(ms) => {
                let delay = ms.map(|ms| ms as f64 / 1000.);
                Ok((
                    None,
                    match (delay, remaining) {
                        (Some(a), Some(b)) => Some(a.min(b)),
                        _ => delay.or(remaining),
                    },
                ))
            }
        }
    }
    pub fn poll(
        &mut self,
        usage: &mut Usage,
        key: Ticket,
        w: &Window,
        source: &str,
    ) -> LedgerResult<Admission> {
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
        let entry = self.queue.remove(&key).unwrap();
        let (_, _, op, symbol, _) = &entry.request;
        if hit.is_none() {
            let local = symbol
                .clone()
                .filter(|_| usage.operations.get(op).is_some_and(|o| o.2.is_some()));
            self.change(w, op, local, source, &mut usage.deltas);
        }
        let warning = usage.warning(self, op, w);
        Ok(Admission::Done((
            entry.request,
            w.3,
            entry.hits,
            hit,
            warning,
        )))
    }
}
