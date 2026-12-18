//! 账户额度。绝对用量属于账户，按执行和来源拆出的未落库增量属于各自的审计批次。
//! 分组用量和最近放行时间由成员直接求和、取最大值，不设分组计数器。
use std::collections::{BTreeMap, BTreeSet};

mod flow;
pub use flow::*;

/// 两个原生模块共享指令词表。CTP 的逻辑撤单与实际柜台撤单分属不同额度。
pub const COMMON_OPERATIONS: &[&str] =
    &["place_order", "cancel_order", "query_order", "query_trades"];
pub const CTP_REQUESTS: &[&str] = &[
    "authenticate",
    "trader_login",
    "query_settlement_status",
    "confirm_settlement",
    "cancel_order_ctp",
    "query_instruments",
    "query_commission_rates",
    "query_margin_rates",
    "query_account",
    "query_positions",
    "query_depth_market_data",
    "query_orders",
    "ctp_query_trades",
    "query_settlement_info",
    "option_exercise",
    "option_abandon",
    "option_self_close",
    "cancel_option_exercise",
    "cancel_option_abandon",
    "cancel_option_self_close",
];
pub const CTP_GROUP: &str = "ctp_td_global";

pub fn operations() -> impl Iterator<Item = &'static str> {
    COMMON_OPERATIONS.iter().chain(CTP_REQUESTS).copied()
}

pub type Bucket = (String, Option<String>, String, String, String);
pub type Stamp = (Option<String>, String);
pub type Request = (u64, i64, String, Option<String>, i64);
pub type Rule = Option<(i64, bool)>;
pub type Rules = [Rule; 3];
pub type Hit = (&'static str, String, (&'static str, i64, i64, bool, i64));
pub type Window = (String, String, String, i64, i64);
pub type Deltas = BTreeMap<(Bucket, String), (i64, i64)>;

#[derive(Default)]
pub struct Quota {
    /// 已装入此账本的日期、时区和历史完整性。业务会话关闭不清空账户基线。
    pub baseline: Option<(String, String, bool)>,
    minute: String,
    counts: BTreeMap<Bucket, i64>,
    last: BTreeMap<Stamp, i64>,
    serial: u64,
    queue: BTreeMap<(i64, u64), Entry>,
    restricted: BTreeMap<String, i64>,
    identity: Option<(String, String)>,
}

pub struct Scope<'a> {
    pub name: &'static str,
    pub key: &'a str,
    pub symbol: Option<&'a str>,
    pub members: &'a [String],
    pub rules: Rules,
}

impl Quota {
    pub fn load(
        &mut self,
        counts: impl IntoIterator<Item = (Bucket, i64)>,
        last: impl IntoIterator<Item = (Stamp, i64)>,
    ) {
        for (key, n) in counts {
            let current = self.counts.entry(key).or_default();
            *current = (*current).max(n);
        }
        for (key, t) in last {
            self.last
                .entry(key)
                .and_modify(|v| *v = (*v).max(t))
                .or_insert(t);
        }
    }

    pub fn prune(&mut self, w: &Window) {
        if self.minute != w.2 {
            if self
                .baseline
                .as_ref()
                .is_some_and(|(day, _, _)| day != &w.0)
            {
                self.baseline = None;
            }
            self.minute.clone_from(&w.2);
            self.counts.retain(|(date, _, kind, start, _), _| {
                date == &w.0 && (kind == "day" || start == &w.2)
            });
            self.restricted.retain(|_, until| *until > w.3);
        }
    }
    pub fn interrupt(&mut self) {
        self.queue.clear();
    }
    fn enqueue(
        &mut self,
        priority: i64,
        operation: String,
        symbol: Option<String>,
        when: i64,
    ) -> u64 {
        self.serial += 1;
        self.queue.insert(
            (priority, self.serial),
            Entry {
                request: (self.serial, priority, operation, symbol, when),
                due: 0,
                deadline: None,
                hits: Vec::new(),
            },
        );
        self.serial
    }
    // 暂无额度的请求不阻塞独立操作。唤醒后仍须逐条核验账户、分组和品种额度。
    fn head(&self, now: i64) -> Option<u64> {
        self.queue
            .iter()
            .find(|(_, e)| e.due <= now)
            .map(|(k, _)| k.1)
    }

    fn turn(&mut self, priority: i64, ticket: u64, now: i64) -> bool {
        // 主动唤醒会提前结束本次定时等待，不能再让上一轮的时间挡住当前票据。
        self.queue.get_mut(&(priority, ticket)).unwrap().due = 0;
        self.head(now) == Some(ticket)
    }

    fn schedule(&mut self, priority: i64, ticket: u64, now: i64, wait: Option<i64>) -> Option<u64> {
        let key = (priority, ticket);
        if let Some(delay) = wait {
            self.queue.get_mut(&key).unwrap().due = now + delay;
        } else {
            self.queue.remove(&key);
        }
        self.head(now)
    }

    pub fn snapshot(&self, window: &Window) -> Self {
        let counts = self
            .counts
            .iter()
            .filter(|((date, _, kind, start, _), _)| {
                date == &window.0 && (kind == "day" || start == &window.2)
            })
            .map(|(k, v)| (k.clone(), *v))
            .collect();
        Self {
            counts,
            last: self.last.clone(),
            ..Default::default()
        }
    }
    pub fn names(&self) -> (BTreeSet<&str>, BTreeSet<&str>) {
        let mut ops = BTreeSet::new();
        let mut symbols = BTreeSet::new();
        for (_, symbol, _, _, op) in self.counts.keys() {
            ops.insert(op.as_str());
            if let Some(s) = symbol {
                symbols.insert(s.as_str());
            }
        }
        (ops, symbols)
    }
    pub fn last(&self, operations: &[String], symbol: Option<&str>) -> Option<i64> {
        operations
            .iter()
            .filter_map(|op| {
                self.last
                    .get(&(symbol.map(str::to_owned), op.clone()))
                    .copied()
            })
            .max()
    }
    pub fn count(
        &self,
        operations: &[String],
        symbol: Option<&str>,
        date: &str,
        kind: &str,
        start: &str,
    ) -> i64 {
        operations
            .iter()
            .map(|op| {
                let key = (
                    date.to_owned(),
                    symbol.map(str::to_owned),
                    kind.to_owned(),
                    start.to_owned(),
                    op.clone(),
                );
                self.counts.get(&key).copied().unwrap_or(0)
            })
            .sum()
    }

    fn outranks(best: Option<&Hit>, blocked: bool, wait: i64) -> bool {
        best.is_none_or(|h| !h.2 .3 && (blocked || wait > h.2 .4))
    }

    fn hit(&self, scope: &Scope<'_>, window: &Window) -> Option<Hit> {
        let (date, day, minute, now, wall) = window;
        let mut best = None;
        for (index, rule) in scope.rules.iter().enumerate() {
            let Some((limit, blocked)) = *rule else {
                continue;
            };
            let (name, value, wait) = match index {
                0 => (
                    "per_day",
                    self.count(scope.members, scope.symbol, date, "day", day),
                    86_400_000 - wall,
                ),
                1 => (
                    "per_minute",
                    self.count(scope.members, scope.symbol, date, "minute", minute),
                    60_000 - wall % 60_000,
                ),
                _ => {
                    let Some(last) = self.last(scope.members, scope.symbol) else {
                        continue;
                    };
                    let elapsed = now - last;
                    if elapsed >= limit {
                        continue;
                    }
                    ("min_interval_ms", elapsed, limit - elapsed)
                }
            };
            if index != 2 && value < limit {
                continue;
            }
            let block = blocked || (index == 1 && limit == 0);
            let hit = (
                scope.name,
                scope.key.to_owned(),
                (name, limit, value, block, wait),
            );
            if block || index == 0 {
                return Some(hit);
            }
            if Self::outranks(best.as_ref(), false, wait) {
                best = Some(hit);
            }
        }
        best
    }

    fn decide<'a>(&self, scopes: impl Iterator<Item = Scope<'a>>, window: &Window) -> Option<Hit> {
        let mut best = None;
        for scope in scopes {
            let Some(hit) = self.hit(&scope, window) else {
                continue;
            };
            if hit.2 .3 {
                return Some(hit);
            }
            if Self::outranks(best.as_ref(), false, hit.2 .4) {
                best = Some(hit);
            }
        }
        best
    }

    fn change(
        &mut self,
        window: &Window,
        op: &str,
        symbol: Option<String>,
        source: &str,
        history: &mut Deltas,
    ) {
        let (date, day, minute, now, _) = window;
        for name in [None, symbol.clone()]
            .into_iter()
            .take(1 + usize::from(symbol.is_some()))
        {
            self.last.insert((name.clone(), op.to_owned()), *now);
            for (kind, start) in [("day", day), ("minute", minute)] {
                let key = (
                    date.clone(),
                    name.clone(),
                    kind.to_owned(),
                    start.clone(),
                    op.to_owned(),
                );
                *self.counts.entry(key.clone()).or_default() += 1;
                let delta = history.entry((key, source.to_owned())).or_default();
                delta.0 += 1;
                delta.1 = delta.1.max(*now);
            }
        }
    }
}

#[test]
fn stalled_placement_never_holds_an_independent_cancel() {
    let mut quota = Quota::default();
    let order = quota.enqueue(100, "place_order".into(), None, 0);
    let cancel = quota.enqueue(100, "cancel_order".into(), None, 0);
    assert!(!quota.turn(100, cancel, 0));
    assert_eq!(quota.schedule(100, order, 0, Some(36_000)), Some(cancel));
    assert!(quota.turn(100, cancel, 1));
    assert_eq!(quota.schedule(100, cancel, 1, None), None);
    assert!(quota.turn(100, order, 36_000));
}
