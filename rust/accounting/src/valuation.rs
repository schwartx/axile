//! 行情选择、估值和增量输出在同一次账本借用中完成。
use crate::{
    channels::Price,
    resident::{LedgerResult, Resident, Updates},
};
use std::collections::HashMap;

pub type CtpInput = (Option<f64>, Option<Price>, Option<Price>, bool, bool, bool);
pub type CtpView<'a> = (Updates<'a>, HashMap<String, Price>, bool);
pub type Marks = HashMap<String, (f64, i64)>;
pub type WalletView<'a> = (Updates<'a>, f64, bool, bool);

impl Resident {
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
        let mut updates = HashMap::new();
        let mut prices = HashMap::new();
        for (symbol, (unit, snapshot, quote, closed, valid, fresh)) in inputs {
            let chosen = if valid {
                self.channels.price(
                    symbol.clone(),
                    day.clone(),
                    snapshot,
                    quote,
                    closed,
                    limit,
                    fresh,
                )
            } else {
                None
            };
            let price = chosen.as_ref().map(|p| p.0);
            if let Some(p) = chosen.as_ref() {
                prices.insert(symbol.clone(), p.clone());
            }
            let row = (chosen, unit, closed, valid);
            if self.channels.sent.get(&symbol) != Some(&row) {
                self.channels.sent.insert(symbol.clone(), row);
                updates.insert(symbol, (price, unit, closed, valid));
            }
        }
        let pending = self.reconciling() || !self.settled();
        Ok(Some((self.mark_updates(updates)?, prices, pending)))
    }
    pub fn estimate_wallet(
        &mut self,
        marks: Marks,
        now: i64,
        age: i64,
        refresh: bool,
    ) -> LedgerResult<Option<WalletView<'_>>> {
        if !self.valid() {
            return Ok(None);
        }
        let mut updates = HashMap::new();
        for symbol in self.symbols() {
            let Some(mark) = marks
                .get(symbol)
                .filter(|m| now.abs_diff(m.1) <= age as u64)
            else {
                return Ok(None);
            };
            if refresh || self.channels.marks.get(symbol) != Some(mark) {
                updates.insert(symbol.to_owned(), (Some(mark.0), None, false, true));
            }
        }
        self.channels.marks = marks;
        let available = self.cash().unwrap().1;
        let pending = !self.settled();
        let projected = self.channels.timestamp != 0;
        Ok(Some((
            self.mark_updates(updates)?,
            available,
            pending,
            projected,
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
