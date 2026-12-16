//! 撤单基准和持久化委托证据只参与核对，不再次入账。
use crate::{
    activity::terminal,
    execution::{confirmed_position, Evidence, Positions},
    resident::{runtime, Key, LedgerResult, Resident},
};
use std::collections::{BTreeMap, HashMap, HashSet};

pub type Basis = (Option<f64>, Vec<Evidence>);
pub struct Review {
    start: Option<f64>,
    orders: BTreeMap<String, Evidence>,
}

fn index(rows: Vec<Evidence>) -> BTreeMap<String, Evidence> {
    rows.into_iter().map(|row| (row.1.clone(), row)).collect()
}
impl Review {
    pub fn new((start, rows): Basis, recorded: Option<Basis>) -> Self {
        let mut review = Self {
            start,
            orders: index(rows),
        };
        if let Some((start, rows)) = recorded {
            let mut other = index(rows);
            if review.orders.keys().all(|k| other.contains_key(k)) {
                review.start = start;
                std::mem::swap(&mut review.orders, &mut other);
            }
            for (id, mut update) in other {
                if let Some(order) = review.orders.get_mut(&id) {
                    if terminal(&update.5) && !terminal(&order.5) {
                        std::mem::swap(order, &mut update)
                    }
                    order.4 = order.4.max(update.4);
                }
            }
        }
        review
    }
    pub fn missing(&self) -> Vec<String> {
        self.orders
            .values()
            .filter(|row| !terminal(&row.5))
            .map(|row| row.1.clone())
            .collect()
    }
    pub fn accept(&mut self, mut row: Evidence) -> f64 {
        let id = row.1.clone();
        if let Some(previous) = self.orders.get(&id) {
            row.4 = row.4.max(previous.4)
        }
        let filled = row.4;
        self.orders.insert(id, row);
        filled
    }
    pub fn finish(&self) -> LedgerResult<(Option<f64>, Positions)> {
        let fills: Positions = self
            .orders
            .iter()
            .map(|(id, o)| (id.clone(), o.4))
            .collect();
        let expected = if fills.values().any(|q| *q != 0.) {
            Some(
                self.start
                    .and_then(|start| {
                        confirmed_position(start, self.orders.values().cloned().collect(), vec![])
                    })
                    .ok_or_else(|| {
                        runtime("旧委托已有成交，缺少可核对的预期持仓，已阻断本次下单")
                    })?,
            )
        } else {
            None
        };
        Ok((expected, fills))
    }
}

impl Resident {
    pub fn begin_cancel(&mut self) -> Vec<Key> {
        let rows = self.session.active(None, true);
        self.session.execution.cancelling = rows
            .iter()
            .map(|(key, f, _)| (key.clone(), (f.0 == "BUY", f.5)))
            .collect();
        rows.into_iter().map(|r| r.0).collect()
    }
    pub fn cancel_deltas(&self) -> HashMap<Key, f64> {
        self.session
            .execution
            .cancelling
            .iter()
            .filter_map(|(key, (buy, old))| {
                let order = self.session.get(key)?;
                let delta = order.fields.5 - old;
                (order.terminal() && delta > 0.)
                    .then(|| (key.clone(), if *buy { delta } else { -delta }))
            })
            .collect()
    }
    pub fn settle_cancel(&mut self, recovered: HashSet<Key>) -> LedgerResult<bool> {
        let changes = self.cancel_deltas();
        self.session.execution.cancelling.clear();
        if changes.is_empty() {
            return Ok(false);
        }
        self.cancel_changes(changes, recovered)?;
        Ok(true)
    }
    pub fn finish_phase(
        &mut self,
        rows: Vec<(String, Option<f64>, Option<bool>)>,
    ) -> LedgerResult<Vec<(f64, Option<bool>)>> {
        let mut results = Vec::with_capacity(rows.len());
        for (symbol, expected, prior) in rows {
            let net = self.net(&symbol)?;
            let matched = expected.map(|q| crate::execution::same(net, q)).or(prior);
            if let Some(task) = self.session.execution.symbols.get_mut(&symbol) {
                task.confirmed = matched
            }
            results.push((net, matched));
        }
        Ok(results)
    }
}
