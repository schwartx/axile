use super::*;

pub type Candidate = (String, f64, bool, bool, bool);
pub type Input = (
    Vec<(String, f64)>,
    Vec<String>,
    HashSet<String>,
    HashSet<String>,
    HashSet<String>,
    bool,
);

#[derive(Default)]
pub struct Targets {
    current: Vec<(String, f64)>,
    previous: Vec<String>,
    closed: HashSet<String>,
    forbidden: HashSet<String>,
    risk: HashSet<String>,
    product_controls: bool,
    deadlines: Option<std::sync::Arc<Deadlines>>,
}

impl From<Input> for Targets {
    fn from((current, previous, closed, forbidden, risk, futures): Input) -> Self {
        // 只有按交易所限定的品种（如 DCE.m）需要额外匹配整类合约。
        let product_controls = futures && forbidden.iter().chain(&risk).any(|s| s.contains('.'));
        Self {
            current,
            previous,
            closed,
            forbidden,
            risk,
            product_controls,
            deadlines: None,
        }
    }
}

pub fn futures_scope(symbol: &str) -> Option<String> {
    crate::china_futures::scope(symbol).map(|(venue, code, _)| format!("{venue}.{code}"))
}

/// 左闭右开；午夜前入场时，次日收盘分钟可超过 1440。
pub fn session_end(start: u16, end: u16, now: u16) -> Option<u16> {
    let overnight = start >= end;
    let stop = if overnight { end + 1440 } else { end };
    let current = if overnight && now < start {
        now + 1440
    } else {
        now
    };
    (start..stop)
        .contains(&current)
        .then_some(if now < end { end } else { stop })
}

pub type Deadlines = HashMap<String, Option<i64>>;

impl Targets {
    pub fn closed_symbols(&self) -> Vec<String> {
        let mut symbols: Vec<_> = self.closed.iter().cloned().collect();
        symbols.sort();
        symbols
    }

    pub fn restrict(&mut self, deadlines: std::sync::Arc<Deadlines>, rows: Vec<Candidate>) {
        self.closed.extend(
            rows.into_iter()
                .map(|r| r.0)
                .filter(|s| !deadlines.contains_key(s)),
        );
        self.deadlines = Some(deadlines);
    }

    fn matches(&self, symbol: &str, codes: &HashSet<String>) -> bool {
        !codes.is_empty()
            && (codes.contains(symbol)
                || self.product_controls && futures_scope(symbol).is_some_and(|p| codes.contains(&p)))
    }
    pub(super) fn excluded(&self, symbol: &str) -> bool {
        self.matches(symbol, &self.forbidden)
    }

    // 当前目标优先，补零项不能覆盖已有目标。
    pub fn candidates(
        &self,
        held: &HashSet<String>,
        include: impl Fn(&str) -> bool,
    ) -> Vec<Candidate> {
        let mut seen = HashSet::new();
        let mut result = Vec::new();
        let mut append = |symbol, weight| {
            if !include(symbol) || !seen.insert(symbol) || self.excluded(symbol) {
                return;
            }
            let risk = self.matches(symbol, &self.risk);
            result.push((
                symbol.to_owned(),
                if risk { 0. } else { weight },
                risk,
                self.closed.contains(symbol)
                    || self
                        .deadlines
                        .as_ref()
                        .is_some_and(|d| !d.contains_key(symbol)),
                held.contains(symbol),
            ));
        };
        for (s, w) in &self.current {
            append(s, *w);
        }
        let mut names: Vec<_> = held.iter().collect();
        names.sort_unstable();
        for s in names.into_iter().chain(&self.previous) {
            append(s, 0.);
        }
        let mut closed: Vec<_> = self.closed.iter().collect();
        closed.sort_unstable();
        for s in closed {
            append(s, 0.);
        }
        result
    }
}

impl Driver {
    pub(super) fn plan(&mut self, book: &mut Resident, batch: &mut Batch) -> LedgerResult<()> {
        let opening = (self.stage == Stage::Reprice).then_some(self.jobs.as_slice());
        let rows = self.targets.candidates(&book.held_symbols()?, |symbol| {
            opening.is_none_or(|jobs| {
                jobs.iter()
                    .any(|j| j.symbol == symbol && j.queue == Queue::Open)
            })
        });
        if book.session.basis.as_ref().is_none_or(|b| b.degraded) {
            let issue = Failure::failed("账户起始持仓不可用，已阻断本次下单");
            self.rejections = rows
                .into_iter()
                .map(|(s, ..)| (s, None, issue.code.clone(), issue.message.clone(), false))
                .collect();
            self.refresh_error = Some(issue);
            self.stage = Stage::Finish;
        } else {
            self.issue(book, Action::Plan(rows), batch);
        }
        Ok(())
    }
}

pub type QuoteFacts = (Option<String>, Option<crate::sizing::Specification>);
pub type QuoteRequests = (Vec<String>, Vec<String>, HashSet<String>);

impl Command {
    pub fn planning_inputs(&self, quantity_offset: bool) -> Vec<(&str, f64, bool)> {
        let Action::Plan(rows) = &self.action else {
            return vec![];
        };
        rows.iter()
            .filter(|r| !r.3)
            .map(|(s, w, ..)| {
                (
                    s.as_str(),
                    *w,
                    quantity_offset && *w != 0. && w.fract() == 0.,
                )
            })
            .collect()
    }

    pub fn quote_requests(
        &self,
        book: &Resident,
        facts: HashMap<String, QuoteFacts>,
    ) -> LedgerResult<QuoteRequests> {
        let Action::Plan(rows) = &self.action else {
            return Err(invalid("非规划命令"));
        };
        let planning = book.planning(
            facts
                .iter()
                .filter(|(_, f)| f.1.is_some())
                .map(|(s, _)| s.as_str()),
        );
        let (mut blocking, mut references, mut unchanged) = (vec![], vec![], HashSet::new());
        for (s, w, _, closed, held) in rows {
            if *closed {
                continue;
            }
            references.push(s.clone());
            let (mode, spec) = facts.get(s).ok_or_else(|| invalid("缺少品种行情条件"))?;
            if let Some(spec) = spec {
                if planning.unchanged(s, *w, spec)? {
                    unchanged.insert(s.clone());
                    continue;
                }
            }
            if *held || *w != 0. || !matches!(mode.as_deref(), Some("quantity" | "lots")) {
                blocking.push(s.clone());
            }
        }
        Ok((blocking, references, unchanged))
    }
}

pub type PricingIssue = (String, String, String, Option<String>);
pub fn pricing_rejection((symbol, code, mode, error): PricingIssue) -> Rejection {
    let blocked = code == "COMMON.MARKET_DATA.UNAVAILABLE" || mode == "quantity";
    let detail = error.as_deref().filter(|v| !v.is_empty()).unwrap_or(&code);
    let message = format!("{symbol} {detail}，无法换算目标数量");
    (symbol, None, code, message, blocked)
}

#[test]
fn night_plan_excludes_day_only_holdings_from_liquidation() {
    let held = HashSet::from(["IF2609".to_owned()]);
    let mut targets = Targets {
        current: vec![("au2612".into(), 1.)],
        ..Default::default()
    };
    let deadlines = HashMap::from([("au2612".into(), Some(95400))]);
    targets.restrict(deadlines.into(), targets.candidates(&held, |_| true));
    let command = Command {
        ticket: 1,
        symbol: String::new(),
        leg: 0,
        action: Action::Plan(targets.candidates(&held, |_| true)),
    };
    assert_eq!(command.planning_inputs(false), [("au2612", 1., false)]);
}
