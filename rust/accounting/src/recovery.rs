//! 撤单基准和持久化委托证据只参与核对，不再次入账。
use crate::{
    activity::terminal,
    execution::{confirmed_position, Evidence, Positions},
    resident::{runtime, Key, LedgerResult, Resident},
};
use std::collections::{BTreeMap, HashMap};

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
    pub fn recover_orders(
        &mut self,
        symbol: String,
        review: &Review,
    ) -> LedgerResult<(Option<f64>, Positions)> {
        let result = review.finish()?;
        // 恢复核对包含查询时才发现的委托，不能再叠加撤单期间的成交。
        for id in result.1.keys() {
            self.session.execution.cancelling.remove(&(symbol.clone(), id.clone()));
        }
        if let Some(q) = result.0 {
            self.recovery.pending.insert(symbol, q);
        }
        Ok(result)
    }
    pub fn begin_cancel(&mut self) -> Vec<Key> {
        let rows = self.session.active(None, true);
        self.session.execution.cancelling =
            rows.iter().map(|(key, f, _)| (key.clone(), f.5)).collect();
        rows.into_iter().map(|r| r.0).collect()
    }
    pub fn cancel_deltas(&self) -> HashMap<Key, f64> {
        self.session
            .execution
            .cancelling
            .iter()
            .filter_map(|(key, old)| {
                let order = self.session.get(key)?;
                let delta = order.fields.5 - old;
                (order.terminal() && delta > 0.).then(|| {
                    (
                        key.clone(),
                        if order.fields.0 == "BUY" {
                            delta
                        } else {
                            -delta
                        },
                    )
                })
            })
            .collect()
    }
    pub fn settle_cancel(&mut self) -> LedgerResult<bool> {
        let changes = self.cancel_deltas();
        self.session.execution.cancelling.clear();
        if changes.is_empty() {
            return Ok(false);
        }
        self.cancel_changes(changes)?;
        Ok(true)
    }
    fn execution_orders(&self, only: Option<(&str, u64)>) -> HashMap<String, Vec<Evidence>> {
        let mut orders = HashMap::<String, Vec<Evidence>>::new();
        for (key, phase) in &self.session.execution.owned {
            if only.is_some_and(|(s, n)| key.0 != s || *phase != n) {
                continue;
            }
            if let Some(entity) = self.account.orders.get(key) {
                orders
                    .entry(key.0.clone())
                    .or_default()
                    .push(entity.read().evidence(key));
            }
        }
        orders
    }
    // 读仓失败只影响本品种的确认。成交证据和明确的策略错误仍应交付。
    fn settlement(
        &self,
        symbol: &str,
        rows: Vec<Evidence>,
        phase_only: bool,
        degraded: bool,
    ) -> (f64, Option<u8>, crate::execution::Outcome) {
        let task = self.session.execution.symbols.get(symbol);
        let position = if degraded { None } else { self.position_quantities(symbol).ok() };
        let net = position.map_or(f64::NAN, |p| p.0);
        let sides = position.map(|p| u8::from(p.1 > 0.) + u8::from(p.2 > 0.));
        let start = task.map_or(net, |t| if phase_only { t.phase_start() } else { t.baseline });
        let target = task.and_then(|t| t.goal());
        let mut outcome = crate::execution::outcome(start, net, target, rows, vec![], false);
        if let Some(t) = task.filter(|t| t.clear_sides || t.futures.is_some()) {
            outcome.5 &= position.is_some_and(|p| t.sides_reached(p));
        }
        (net, sides, outcome)
    }

    pub fn execution_outcome(&self, symbol: &str) -> (f64, Option<u8>, crate::execution::Outcome) {
        let phase = self.session.execution.symbols.get(symbol).map_or(0, |t| t.phase);
        let rows = self.execution_orders(Some((symbol, phase))).remove(symbol).unwrap_or_default();
        self.settlement(symbol, rows, true, false)
    }

    // 仅替换本轮有委托的品种。未终态由委托恢复负责，不能用旧的数量代替新证据。
    fn checkpoint(&mut self, symbol: &str, expected: Option<f64>) {
        self.recovery.resolved.remove(symbol);
        if let Some(q) = expected {
            self.recovery.pending.insert(symbol.to_owned(), q);
        } else {
            self.recovery.pending.remove(symbol);
        }
    }

    pub fn resolved_positions(&self) -> Positions {
        self.recovery.resolved.iter().filter(|(symbol, qty)| {
            self.net(symbol).is_ok_and(|net| crate::execution::same(net, **qty))
        }).map(|(symbol, qty)| (symbol.clone(), *qty)).collect()
    }

    pub fn checkpoint_positions(&mut self) -> Positions {
        let mut positions = Positions::new();
        for (symbol, rows) in self.execution_orders(None) {
            let Some(task) = self.session.execution.symbols.get(&symbol) else {
                continue;
            };
            let expected = confirmed_position(task.baseline, rows, vec![]);
            self.checkpoint(&symbol, expected);
            if let Some(q) = expected {
                positions.insert(symbol, q);
            }
        }
        positions
    }

    pub fn finish_phase(
        &mut self,
        symbols: Vec<String>,
        degraded: bool,
    ) -> Vec<(f64, crate::execution::Outcome)> {
        let mut orders = self.execution_orders(None);
        // 先生成全部结论，再发布恢复记录，不在逐品种循环中传播读仓错误。
        let results: Vec<_> = symbols.iter().map(|symbol| {
            let rows = orders.remove(symbol).unwrap_or_default();
            let owned = !rows.is_empty();
            let (net, _, mut outcome) = self.settlement(symbol, rows, false, degraded);
            if !owned && self.recovery.resolved.get(symbol).is_some_and(|q| crate::execution::same(net, *q)) {
                outcome.0 = self.recovery.resolved.get(symbol).copied();
                outcome.1 = Some(true);
            }
            (net, outcome, owned)
        }).collect();
        symbols.into_iter().zip(results).map(|(symbol, (net, outcome, owned))| {
            if owned {
                self.checkpoint(&symbol, outcome.0.filter(|_| outcome.1 != Some(true)));
            }
            (net, outcome)
        }).collect()
    }
}
