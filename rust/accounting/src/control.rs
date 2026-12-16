//! 账户额度。绝对用量属于账户，按执行和来源拆出的未落库增量属于各自的审计批次。
//! 分组用量和最近放行时间由成员直接求和、取最大值，不设分组计数器。
use std::collections::{BTreeMap, BTreeSet};

pub type Bucket = (String, Option<String>, String, String, String);
pub type Stamp = (Option<String>, String);
pub type Request = (u64, i64, String, Option<String>, i64);
pub type Rule = Option<(i64, bool)>;
pub type Rules = [Rule; 3];
pub type Hit = (&'static str, String, (&'static str, i64, i64, bool, i64));
pub type Window = (String, String, String, i64, i64);
pub type Deltas = BTreeMap<(Bucket, String), i64>;

#[derive(Default, Clone)]
pub struct Quota {
    counts: BTreeMap<Bucket, i64>,
    last: BTreeMap<Stamp, i64>,
    serial: u64,
    queue: BTreeMap<(i64, u64), Request>,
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

    pub fn merge(&mut self, other: &Self) {
        self.load(other.counts.clone(), other.last.clone());
    }

    pub fn enqueue(
        &mut self,
        priority: i64,
        operation: String,
        symbol: Option<String>,
        when: i64,
    ) -> u64 {
        self.serial += 1;
        self.queue.insert(
            (priority, self.serial),
            (self.serial, priority, operation, symbol, when),
        );
        self.serial
    }
    pub fn head(&self) -> Option<u64> {
        self.queue.first_key_value().map(|(k, _)| k.1)
    }
    pub fn leave(&mut self, priority: i64, ticket: u64) -> Option<u64> {
        let notify = self.head() == Some(ticket);
        self.queue.remove(&(priority, ticket));
        if notify {
            self.head()
        } else {
            None
        }
    }

    pub fn waiting(&self) -> Vec<Request> {
        self.queue.values().cloned().collect()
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
            if best
                .as_ref()
                .is_none_or(|(_, _, (_, _, _, _, w))| wait > *w)
            {
                best = Some(hit);
            }
        }
        best
    }

    pub fn decide<'a>(
        &self,
        scopes: impl Iterator<Item = Scope<'a>>,
        window: &Window,
    ) -> Option<Hit> {
        let mut best = None;
        for scope in scopes {
            let Some(hit) = self.hit(&scope, window) else {
                continue;
            };
            if hit.2 .3 {
                return Some(hit);
            }
            if best
                .as_ref()
                .is_none_or(|(_, _, (_, _, _, _, w))| hit.2 .4 > *w)
            {
                best = Some(hit);
            }
        }
        best
    }

    pub fn change(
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
                *history.entry((key, source.to_owned())).or_default() += 1;
            }
        }
    }
}
