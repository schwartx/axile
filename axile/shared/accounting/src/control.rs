//! 账户额度。绝对用量属于账户，按执行和来源拆出的未落库增量属于各自的审计批次。
//! 分组用量和最近放行时间由成员直接求和、取最大值，不设分组计数器。
use std::collections::{BTreeMap, BTreeSet};

mod flow;
pub use flow::*;

pub type Bucket = (String, Option<String>, String, String, String);
pub type Stamp = (Option<String>, String);
pub type Request = (u64, i64, String, Option<String>, i64);
pub type Rule = Option<(i64, bool)>;
pub type Rules = [Rule; 3];
pub type Hit = (&'static str, String, (&'static str, i64, i64, bool, i64));
pub type Window = (String, String, String, i64, i64);
type Deltas = BTreeMap<(Bucket, String), (i64, i64)>;

// 次数上限为零时，切换日或分钟窗口也没有可用额度。
fn hard_block(index: usize, (limit, blocked): (i64, bool)) -> bool {
    blocked || (index < 2 && limit == 0)
}

fn in_window((date, _, kind, start, _): &Bucket, w: &Window) -> bool {
    date == &w.0 && (kind == "day" || start == &w.2)
}

fn buckets(w: &Window, op: &str, symbol: Option<&str>) -> [Bucket; 2] {
    [("day", &w.1), ("minute", &w.2)].map(|(kind, start)| {
        (
            w.0.clone(),
            symbol.map(str::to_owned),
            kind.into(),
            start.clone(),
            op.into(),
        )
    })
}

#[derive(Default)]
pub struct Quota {
    /// 已装入此账本的日期、时区和历史完整性。业务会话关闭不清空账户基线。
    pub baseline: Option<(String, String, bool)>,
    minute: String,
    counts: BTreeMap<Bucket, i64>,
    last: BTreeMap<Stamp, i64>,
    serial: u64,
    queue: BTreeMap<Ticket, Entry>,
    ready: BTreeSet<Ticket>,
    gates: BTreeMap<GateKey, Gate>,
    timers: BTreeSet<(i64, GateKey)>,
    reservations: BTreeMap<Ticket, Entry>,
    held: BTreeMap<Ticket, Vec<(GateKey, bool)>>,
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
            self.counts.retain(|key, _| in_window(key, w));
            self.restricted.retain(|_, until| *until > w.3);
        }
    }
    pub fn interrupt(&mut self) {
        self.queue.clear();
        self.ready.clear();
        self.gates.clear();
        self.timers.clear();
        self.reservations.clear();
        self.held.clear();
    }

    pub fn names(&self, w: &Window) -> (BTreeSet<&str>, BTreeSet<&str>) {
        let mut ops = BTreeSet::new();
        let mut symbols = BTreeSet::new();
        for (_, symbol, _, _, op) in self.counts.keys().filter(|key| in_window(key, w)) {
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
                    ("min_interval_ms", elapsed, limit.saturating_sub(elapsed))
                }
            };
            let exceeded = if index == 2 {
                value < limit
            } else {
                value >= limit
            };
            let block = hard_block(index, (limit, blocked));
            if !exceeded {
                continue;
            }
            let hit = (
                scope.name,
                scope.key.to_owned(),
                (name, limit, value, block, wait),
            );
            // 日额度等待仍优先于其他等待，但不能覆盖后面的硬阻断。
            if block {
                return Some(hit);
            }
            if best
                .as_ref()
                .is_none_or(|(_, _, (kind, _, _, _, w))| *kind != "per_day" && wait > *w)
            {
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
            if best
                .as_ref()
                .is_none_or(|(_, _, (_, _, _, _, w))| hit.2 .4 > *w)
            {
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
        let now = window.3;
        for name in std::iter::once(None).chain(symbol.map(Some)) {
            self.last.insert((name.clone(), op.to_owned()), now);
            for key in buckets(window, op, name.as_deref()) {
                *self.counts.entry(key.clone()).or_default() += 1;
                let delta = history.entry((key, source.to_owned())).or_default();
                delta.0 += 1;
                delta.1 = delta.1.max(now);
            }
        }
    }
}
