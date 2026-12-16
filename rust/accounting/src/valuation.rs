//! 行情选择、估值和增量输出在同一次账本借用中完成。
use crate::{
    channels::Price,
    resident::{LedgerResult, Resident, Updates},
};
use std::collections::HashMap;

pub type CtpInput = (Option<f64>, Option<Price>, bool, bool, bool);
pub type CtpView<'a> = (Updates<'a>, HashMap<String, Price>, bool, f64);
pub type WalletView<'a> = (
    Updates<'a>,
    (f64, f64),
    bool,
    bool,
    HashMap<String, (f64, i64)>,
);

#[derive(Default, PartialEq)]
pub struct CtpMarket {
    last: Option<Price>,
    unit: Option<f64>,
    closed: bool,
    valid: bool,
    enabled: bool,
}
impl CtpMarket {
    fn quote(&self) -> crate::Market {
        crate::Market {
            price: self.last.as_ref().filter(|_| self.enabled).map(|p| p.0),
            unit: self.unit,
            closed: self.closed,
            valid: self.valid,
        }
    }
}
impl Resident {
    pub fn ctp_basis(&mut self, day: String, snapshots: HashMap<String, Price>, limit: f64) {
        if self.channels.day != day {
            self.channels.day = day;
            self.channels.prices.clear();
        }
        for (s, p) in snapshots {
            let market = self.channels.prices.entry(s).or_default();
            if p.1 <= limit && market.last.as_ref().is_none_or(|old| old.1 < p.1) {
                market.last = Some(p);
            }
        }
    }
    pub fn estimate_ctp(
        &mut self,
        revision: u64,
        day: String,
        limit: f64,
        inputs: HashMap<String, CtpInput>,
    ) -> LedgerResult<Option<CtpView<'_>>> {
        if self.revision() != revision || !self.valid() {
            return Ok(None);
        }
        let pending = self.reconciling() || !self.settled();
        let live = self.account.live.as_mut().unwrap();
        let markets = &mut self.channels.prices;
        let rollover = self.channels.day != day;
        if rollover {
            markets.clear();
            self.channels.day = day;
        }
        for (symbol, (unit, quote, closed, valid, fresh)) in inputs {
            let m = markets.entry(symbol.clone()).or_default();
            let previous = m.quote();
            let mut changed = rollover;
            if let Some(q) = quote.filter(|q| {
                valid
                    && (fresh
                        || (closed
                            && q.1 > 0.
                            && q.1 <= limit
                            && m.last.as_ref().is_none_or(|p| q.1 >= p.1)))
            }) {
                if m.last.as_ref() != Some(&q) {
                    m.last = Some(q);
                    changed = true;
                }
            }
            m.unit = unit;
            m.closed = closed;
            m.valid = valid;
            m.enabled = valid && (closed || fresh);
            let reprice = rollover || previous != m.quote();
            if changed || reprice {
                live.dirty(&symbol, reprice);
            }
        }
        let mut rows = Vec::new();
        let mut prices = HashMap::new();
        let base = live.book().balance;
        let (equity, expired, projected) = live.mark_with(
            |s, _| markets.get(s).map(CtpMarket::quote).unwrap_or_default(),
            |i, leg, mark| {
                if let Some(p) = markets
                    .get(&leg.symbol)
                    .filter(|m| m.enabled)
                    .and_then(|m| m.last.as_ref())
                {
                    prices.insert(leg.symbol.clone(), p.clone());
                }
                rows.push((i, crate::resident::marked(leg, mark)));
            },
        );
        Ok(Some((
            (equity, rows, expired, projected),
            prices,
            pending,
            base,
        )))
    }
    pub fn wallet_mark(&mut self, symbol: String, price: f64, time: i64, now: i64, age: u64) {
        if now.abs_diff(time) > age
            || self
                .channels
                .marks
                .get(&symbol)
                .is_some_and(|p| p.1 >= time)
        {
            return;
        }
        let previous = self.channels.marks.insert(symbol.clone(), (price, time));
        if let Some(live) = &mut self.account.live {
            live.dirty(&symbol, previous.is_none_or(|p| p.0 != price));
        }
    }
    pub fn clear_marks(&mut self, symbol: Option<&str>) {
        self.channels
            .marks
            .retain(|s, _| symbol.is_some_and(|k| k != s));
    }
    pub fn estimate_wallet(&mut self, now: i64, age: u64) -> LedgerResult<Option<WalletView<'_>>> {
        let marks = &self.channels.marks;
        if !self.valid()
            || self
                .symbols()
                .iter()
                .any(|s| marks.get(*s).is_none_or(|p| now.abs_diff(p.1) > age))
        {
            return Ok(None);
        }
        let pending = !self.settled();
        let live = self.account.live.as_mut().unwrap();
        let cash = (live.wallet.snapshot_equity, live.cash.1);
        let mut rows = Vec::new();
        let mut changed = HashMap::new();
        let (equity, expired, projected) = live.mark_with(
            |s, _| crate::Market {
                price: Some(marks[s].0),
                ..Default::default()
            },
            |i, leg, mark| {
                changed.insert(leg.symbol.clone(), marks[&leg.symbol]);
                rows.push((i, crate::resident::marked(leg, mark)));
            },
        );
        Ok(Some((
            (equity, rows, expired, projected),
            cash,
            pending,
            self.channels.timestamp != 0,
            changed,
        )))
    }
}
pub type ValueInput = (f64, f64, Option<f64>, Option<f64>);
pub type Values = (Option<f64>, Vec<(Option<f64>, Option<f64>)>);
pub fn values(rows: Vec<ValueInput>) -> Values {
    let rows: Vec<_> = rows
        .into_iter()
        .map(|(qty, multiple, cost, price)| {
            let units = qty * multiple;
            (
                price.map(|p| crate::notional(qty, p, multiple)),
                cost.filter(|_| units > 0.).map(|v| v / units),
            )
        })
        .collect();
    (rows.iter().map(|row| row.0).sum(), rows)
}
