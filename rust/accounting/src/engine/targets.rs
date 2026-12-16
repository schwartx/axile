use super::*;

pub type Candidate = (String, f64, bool, bool, bool);
pub type Input = (
    Vec<(String, f64)>,
    Vec<String>,
    HashSet<String>,
    HashSet<String>,
    HashSet<String>,
    Vec<(String, String)>,
);

#[derive(Default)]
pub struct Targets {
    current: Vec<(String, f64)>,
    previous: Vec<String>,
    closed: HashSet<String>,
    forbidden: HashSet<String>,
    risk: HashSet<String>,
    products: Vec<(String, String)>,
}

impl From<Input> for Targets {
    fn from((current, previous, closed, forbidden, risk, products): Input) -> Self {
        Self {
            current,
            previous,
            closed,
            forbidden,
            risk,
            products,
        }
    }
}

pub fn futures_scope(symbol: &str, products: &[(String, String)]) -> Option<String> {
    let symbol = symbol.trim();
    let (market, local) = symbol
        .split_once('.')
        .map_or((None, symbol), |(m, c)| (Some(m), c));
    let name = local.trim_end_matches(|c: char| c.is_ascii_digit());
    if !matches!(local.len() - name.len(), 0 | 3 | 4) {
        return None;
    }
    let mut hits = products.iter().filter(|(m, c)| {
        c.eq_ignore_ascii_case(name) && market.is_none_or(|s| s.eq_ignore_ascii_case(m))
    });
    let (m, c) = hits.next()?;
    hits.next().is_none().then(|| format!("{m}.{c}"))
}

impl Targets {
    pub(super) fn matches(&self, symbol: &str, codes: &HashSet<String>) -> bool {
        !codes.is_empty()
            && (codes.contains(symbol)
                || futures_scope(symbol, &self.products).is_some_and(|p| codes.contains(&p)))
    }
    pub(super) fn excluded(&self, symbol: &str) -> bool {
        self.matches(symbol, &self.forbidden)
    }

    // 只有首次规划和旧单核对完成后重新发现持仓。第二阶段只重估已经获准的开仓任务。
    fn candidates(&self, book: &Resident, opening: Option<&[Job]>) -> LedgerResult<Vec<Candidate>> {
        let held = book.held_symbols()?;
        let mut seen = HashSet::new();
        let mut result = Vec::new();
        let mut append = |symbol: &String, weight: f64| {
            if opening.is_some_and(|jobs| {
                !jobs
                    .iter()
                    .any(|j| j.symbol == *symbol && j.queue == Queue::Open)
            }) || !seen.insert(symbol.clone())
                || self.excluded(symbol)
            {
                return;
            }
            let risk = self.matches(symbol, &self.risk);
            result.push((
                symbol.clone(),
                if risk { 0. } else { weight },
                risk,
                self.closed.contains(symbol),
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
        Ok(result)
    }
}

impl Driver {
    pub(super) fn plan(&mut self, book: &mut Resident, batch: &mut Batch) -> LedgerResult<()> {
        let opening = (self.stage == Stage::Reprice).then_some(self.jobs.as_slice());
        let rows = self.targets.candidates(book, opening)?;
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
