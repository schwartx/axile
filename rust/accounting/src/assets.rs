//! 柜台原始估值与扩展字段只对应安装时的版本。回报后数量从实时账本投影。
use crate::resident::{runtime, LedgerResult, Resident};
use std::collections::HashMap;

pub type Header = (f64, f64, Option<f64>, String, String, String, String);
pub type Detail = (
    String,
    bool,
    f64,
    f64,
    Option<f64>,
    Option<f64>,
    String,
    Option<f64>,
);
pub type Prices = (f64, String, HashMap<String, Option<f64>>);
pub type BasisRow = (Header, Vec<Detail>);

pub struct Basis {
    pub revision: u64,
    pub degraded: bool,
    header: Header,
    rows: Vec<Detail>,
    symbols: HashMap<String, Vec<usize>>,
}

impl Basis {
    pub fn new(revision: u64, degraded: bool, (header, rows): BasisRow) -> Self {
        let mut symbols = HashMap::<String, Vec<usize>>::new();
        for (i, row) in rows.iter().enumerate() {
            symbols.entry(row.0.clone()).or_default().push(i);
        }
        Self {
            revision,
            degraded,
            header,
            rows,
            symbols,
        }
    }

    pub fn prices(&self, stock: bool) -> LedgerResult<Prices> {
        let mut prices = HashMap::new();
        for row in &self.rows {
            let price = if stock {
                row.4.filter(|v| *v != 0. && row.2 != 0.).map(|v| v / row.2)
            } else {
                row.7
            };
            prices.insert(row.0.clone(), price);
        }
        Ok((self.header.0, self.header.4.clone(), prices))
    }

    pub fn header(&self) -> Header {
        let h = &self.header;
        (
            h.0,
            h.1,
            h.2,
            h.3.clone(),
            h.4.clone(),
            h.5.clone(),
            h.6.clone(),
        )
    }

    pub fn details(&self, symbol: Option<&str>) -> Vec<Detail> {
        let copy = |r: &Detail| (r.0.clone(), r.1, r.2, r.3, r.4, r.5, r.6.clone(), r.7);
        match symbol {
            None => self.rows.iter().map(copy).collect(),
            Some(s) => self
                .symbols
                .get(s)
                .into_iter()
                .flatten()
                .map(|&i| copy(&self.rows[i]))
                .collect(),
        }
    }
}

impl Resident {
    pub fn require_run(&self, execution: Option<&str>) -> LedgerResult<()> {
        if execution.is_some() && self.execution() != execution {
            return Err(runtime("账户执行已切换，禁止继续使用旧会话"));
        }
        if let Some(reason) = self.interruption() {
            return Err(runtime(reason.to_owned()));
        }
        Ok(())
    }
}

impl Basis {
    pub fn net(&self, symbol: &str) -> f64 {
        self.symbols
            .get(symbol)
            .into_iter()
            .flatten()
            .map(|&i| {
                let row = &self.rows[i];
                if row.1 {
                    row.2
                } else {
                    -row.2
                }
            })
            .sum()
    }
}

pub type Quote = (f64, Option<f64>, String, f64);
pub type QuoteWindow = (f64, f64, f64, f64);
pub type Selected = HashMap<String, (Option<f64>, Option<String>)>;
pub type Estimate<'a> = (
    f64,
    String,
    f64,
    Selected,
    crate::resident::Updates<'a>,
    bool,
);

impl Resident {
    pub fn estimate_last(
        &mut self,
        stock: bool,
        closed: bool,
        quotes: HashMap<String, Quote>,
        window: QuoteWindow,
    ) -> LedgerResult<Option<Estimate<'_>>> {
        let Some(basis) = self.session.basis.as_ref().filter(|_| self.valid()) else {
            return Ok(None);
        };
        let (base, time, prices) = basis.prices(stock)?;
        let (observed, now, max_age, future) = window;
        let mut inputs = HashMap::new();
        let mut selected = HashMap::new();
        for symbol in self.symbols() {
            let mut price = prices.get(symbol).copied().flatten();
            let mut unit = None;
            let mut stamp = None;
            let quote = if stock {
                self.channels
                    .stock_ticks
                    .get(symbol)
                    .map(|(price, timestamp, stamp)| (price, None, stamp, *timestamp))
            } else {
                quotes.get(symbol).map(|(p, m, s, t)| (p, *m, s, *t))
            };
            if let Some((last, multiple, updated, timestamp)) = quote {
                let age = now - timestamp / 1000.;
                if *last > 0.
                    && last.is_finite()
                    && timestamp >= observed
                    && (closed || (timestamp > 0. && (-future..=max_age).contains(&age)))
                {
                    price = Some(if stock && price != Some(*last) {
                        f64::from(*last as f32)
                    } else {
                        *last
                    });
                    unit = multiple;
                    stamp = Some(updated.clone());
                }
            }
            inputs.insert(symbol.to_owned(), (price, unit, closed, true));
            selected.insert(symbol.to_owned(), (price, stamp));
        }
        let available = self.cash().unwrap().1;
        let reconciling = self.reconciling() || !self.settled();
        Ok(Some((
            base,
            time,
            available,
            selected,
            self.mark_updates(inputs)?,
            reconciling,
        )))
    }
    pub fn observed_at(&self) -> Option<&str> {
        self.session.basis.as_ref().map(|b| b.header.4.as_str())
    }
}

impl Resident {
    pub fn clear_targets(
        &self,
        include_frozen: bool,
    ) -> LedgerResult<(crate::execution::Positions, crate::execution::Positions)> {
        let mut targets = HashMap::new();
        let mut previous = HashMap::new();
        let view = self.read_assets(None, self.execution())?;
        let total: Option<f64> = view.1.iter().map(|row| row.4).sum();
        for (symbol, long, qty, free, value, _, _, _) in view.1 {
            if qty > 0. && (include_frozen || free > 0.) {
                targets.insert(symbol.clone(), 0.);
            }
            if let (Some(total), Some(value)) = (
                total.filter(|n| *n > 0.),
                value.filter(|n| *n > 0. && qty > 0.),
            ) {
                *previous.entry(symbol).or_default() += if long { value / total } else { -value / total };
            }
        }
        for (symbol, _, qty, _, _, frozen) in view.2 {
            if qty > 0. && (include_frozen || qty > frozen) {
                targets.insert(symbol.into(), 0.);
            }
        }
        Ok((targets, previous))
    }
}
