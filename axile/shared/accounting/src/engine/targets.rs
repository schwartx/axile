use super::*;

pub type Candidate = (String, f64, bool, bool);
pub type Input = (
    Vec<(String, f64)>,
    HashSet<String>,
    HashSet<String>,
    HashSet<String>,
    bool,
);

#[derive(Default)]
pub struct Targets {
    pub(super) reduction: Option<ExecutionRequest>,
    sides: Option<std::collections::BTreeMap<String, [f64; 2]>>,
    current: Vec<(String, f64)>,
    closed: HashSet<String>,
    forbidden: HashSet<String>,
    risk: HashSet<String>,
    product_controls: bool,
    deadlines: Option<std::sync::Arc<Deadlines>>,
}

impl From<Input> for Targets {
    fn from((current, closed, forbidden, risk, futures): Input) -> Self {
        // 只有按交易所限定的品种（如 DCE.m）需要额外匹配整类合约。
        let product_controls = futures && forbidden.iter().chain(&risk).any(|s| s.contains('.'));
        Self {
            reduction: None,
            sides: None,
            current,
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

/// 同一轮使用启动时的交易窗口，撤单后新增的持仓也按同一基准判断。
pub struct Deadlines {
    pub known: HashMap<String, Option<i64>>,
    pub market: crate::market::MarketSession,
    pub at: chrono::DateTime<chrono::FixedOffset>,
}

impl Deadlines {
    pub fn session(&self, symbol: &str) -> Result<crate::market::ProductSession, String> {
        match self.known.get(symbol) {
            Some(end) => Ok(crate::market::ProductSession::Open(*end)),
            None => self.market.product_session(symbol, self.at),
        }
    }
}

impl Targets {
    pub(super) fn scope_reduction(&mut self, request: ExecutionRequest) -> LedgerResult<()> {
        if self.excluded(&request.symbol) || self.matches(&request.symbol, &self.risk) {
            return Err(invalid("合约已禁用或需由强制清仓接管"));
        }
        self.current = vec![(request.symbol.clone(), 0.)];
        self.sides = None;
        self.reduction = Some(request);
        Ok(())
    }

    pub fn set_sides(&mut self, pairs: std::collections::BTreeMap<String, [f64; 2]>) {
        // 每个合约只请求一次行情。两侧都需按相同规格各自定量，不以净额判断是否需要行情。
        self.current = pairs
            .iter()
            .map(|(s, [l, r])| (s.clone(), l.max(*r)))
            .collect();
        self.sides = Some(pairs);
    }

    pub fn sides(&self, symbol: &str) -> Option<[f64; 2]> {
        self.sides.as_ref().map(|pairs| {
            if self.matches(symbol, &self.risk) {
                [0.; 2]
            } else {
                pairs.get(symbol).copied().unwrap_or_default()
            }
        })
    }
    pub fn symbols(&self) -> impl Iterator<Item = &String> {
        self.current.iter().map(|(s, _)| s)
    }
    pub fn closed_symbols(&self) -> Vec<String> {
        let mut symbols: Vec<_> = self.closed.iter().cloned().collect();
        symbols.sort();
        symbols
    }

    pub fn restrict(&mut self, deadlines: std::sync::Arc<Deadlines>, rows: Vec<Candidate>) {
        self.closed
            .extend(rows.into_iter().filter(|r| r.3).map(|r| r.0));
        self.deadlines = Some(deadlines);
    }

    fn matches(&self, symbol: &str, codes: &HashSet<String>) -> bool {
        !codes.is_empty()
            && (codes.contains(symbol)
                || self.product_controls
                    && futures_scope(symbol).is_some_and(|p| codes.contains(&p)))
    }
    pub(super) fn excluded(&self, symbol: &str) -> bool {
        self.matches(symbol, &self.forbidden)
    }

    // 当前目标优先，补零项不能覆盖已有目标。
    pub fn include_resident(&mut self, symbol: String) {
        if !self.current.iter().any(|(s, _)| s == &symbol) {
            self.current.push((symbol, 0.));
        }
    }
    pub fn candidates(
        &self,
        held: &HashSet<String>,
        include: impl Fn(&str) -> bool,
    ) -> Vec<Candidate> {
        let mut seen = HashSet::new();
        let mut result = Vec::new();
        let mut append = |symbol, weight| {
            if self.reduction.as_ref().is_some_and(|r| r.symbol != symbol)
                || !include(symbol)
                || !seen.insert(symbol)
                || self.excluded(symbol)
            {
                return;
            }
            let risk = self.matches(symbol, &self.risk);
            result.push((
                symbol.to_owned(),
                if risk { 0. } else { weight },
                risk,
                self.closed.contains(symbol),
            ));
        };
        for (s, w) in &self.current {
            append(s, *w);
        }
        let mut names: Vec<_> = held.iter().collect();
        names.sort_unstable();
        for s in names {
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
        let mut rows = self.targets()?.candidates(&book.held_symbols()?, |symbol| {
            opening.is_none_or(|jobs| {
                jobs.iter()
                    .any(|j| j.instance.symbol == symbol && j.queue == Queue::Open)
            })
        });
        if let Some(deadlines) = &self.targets()?.deadlines {
            for (symbol, _, _, closed) in &mut rows {
                if !*closed {
                    *closed = matches!(
                        deadlines.session(symbol).map_err(invalid)?,
                        crate::market::ProductSession::Closed
                    );
                }
            }
        }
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

pub type PricingIssue = (String, String, String, Option<String>);
pub fn pricing_rejection((symbol, code, mode, error): PricingIssue) -> Rejection {
    let blocked = code == "COMMON.MARKET_DATA.UNAVAILABLE" || mode == "quantity";
    let detail = error.as_deref().filter(|v| !v.is_empty()).unwrap_or(&code);
    let message = format!("{symbol} {detail}，无法换算目标数量");
    (symbol, None, code, message, blocked)
}
