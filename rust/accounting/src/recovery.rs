//! 撤单基准和持久化委托证据只参与核对，不再次入账。
use crate::{
    activity::terminal,
    execution::{confirmed_position, Evidence, Positions},
    resident::{runtime, Key, LedgerResult, Resident},
};
use std::collections::{BTreeMap, HashMap, HashSet};

// 连接有效时按委托身份读取最新有效成交。断线时才把不可再更新的证据固化成数量。
pub(crate) struct Pending {
    start: f64,
    // 通常为零。恢复时，持久化证据可能比当前连接的回报更完整。
    pub(crate) orders: BTreeMap<Key, f64>,
}

impl Pending {
    pub(crate) fn recorded(qty: f64) -> Self {
        Self {
            start: qty,
            orders: BTreeMap::new(),
        }
    }
    fn quantity(&self, account: &crate::Account) -> f64 {
        self.orders.iter().fold(self.start, |net, (key, minimum)| {
            let order = account.orders[key].read();
            net + order.signed(order.effective().max(*minimum))
        })
    }
}

impl Resident {
    pub(crate) fn freeze_recovery(&mut self) {
        for pending in self.recovery.pending.values_mut() {
            *pending = Pending::recorded(pending.quantity(&self.account));
        }
        self.recovery.resolved.clear();
    }

    pub fn resolve(&mut self, skip: HashSet<String>, degraded: bool) -> Positions {
        let mut remaining = Positions::new();
        let mut matched = Vec::new();
        for (symbol, pending) in &self.recovery.pending {
            if skip.contains(symbol) {
                continue;
            }
            let expected = pending.quantity(&self.account);
            if !degraded
                && self
                    .net(symbol)
                    .is_ok_and(|net| crate::execution::same(net, expected))
            {
                matched.push((symbol.clone(), expected));
            } else {
                remaining.insert(symbol.clone(), expected);
            }
        }
        for (symbol, qty) in matched {
            self.recovery.pending.remove(&symbol);
            if let Some(task) = self.session.execution.symbols.get_mut(&symbol) {
                task.baseline = qty;
            }
            self.recovery.resolved.insert(symbol, qty);
        }
        remaining
    }
}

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
    pub fn accept_terminal(&mut self, book: &Resident, key: Key) -> Option<f64> {
        let order = book.session.get(&key).filter(|o| o.terminal())?;
        Some(self.accept(order.evidence(&key)))
    }

    fn finish(&self) -> LedgerResult<(Option<f64>, Positions)> {
        let fills: Positions = self
            .orders
            .iter()
            .map(|(id, o)| (id.clone(), o.4))
            .collect();
        let has_fills = fills.values().any(|q| *q != 0.);
        let expected = if self.orders.is_empty() {
            None
        } else {
            let start = self.start.or_else(|| (!has_fills).then_some(0.));
            let quantity = start
                .and_then(|start| confirmed_position(start, self.orders.values()))
                .ok_or_else(|| runtime("旧委托终态或预期持仓无法核对，已阻断本次下单"))?;
            has_fills.then_some(quantity)
        };
        Ok((expected, fills))
    }
}

impl Resident {
    pub fn recover_orders(
        &mut self,
        symbol: String,
        review: &mut Review,
    ) -> LedgerResult<(Option<f64>, Positions)> {
        let mut pending = Pending::recorded(0.);
        for row in review.orders.values_mut() {
            let key = (symbol.clone(), row.1.clone());
            if row.0 != symbol {
                return Err(runtime("恢复委托品种不匹配，已阻断本次下单"));
            }
            let Some(order) = self.session.get(&key) else {
                continue;
            };
            if !order.terminal()
                || order.fields.0 != row.2
                || !crate::execution::same_fill(order.fields.2, row.3)
            {
                return Err(runtime("旧委托与当前柜台委托不一致，已阻断本次下单"));
            }
            let filled = order.effective();
            pending
                .orders
                .insert(key, if row.4 > filled { row.4 } else { 0. });
            row.4 = row.4.max(filled);
            pending.start -= order.signed(row.4);
        }
        let result = review.finish()?;
        // 恢复核对包含查询时才发现的委托，不能再叠加撤单期间的成交。
        for id in result.1.keys() {
            self.session
                .execution
                .cancelling
                .remove(&(symbol.clone(), id.clone()));
        }
        if let Some(q) = result.0 {
            pending.start += q;
            self.recovery.pending.insert(symbol, pending);
        }
        Ok(result)
    }
    pub fn begin_cancel(&mut self) -> Vec<Key> {
        let orders = self.session.cancellation_basis();
        let mut keys: Vec<_> = orders.keys().cloned().collect();
        keys.sort();
        self.session.execution.cancelling = orders;
        keys
    }
    pub fn cancel_deltas(&mut self) -> HashMap<Key, f64> {
        std::mem::take(&mut self.session.execution.cancelling)
            .into_iter()
            .filter_map(|(key, old)| {
                let order = self.session.get(&key)?;
                let delta = order.effective() - old;
                (order.terminal() && delta > 0.).then(|| (key, order.signed(delta)))
            })
            .collect()
    }
    pub fn settle_cancel(&mut self) -> LedgerResult<bool> {
        let changes = self.cancel_deltas();
        let changed = !changes.is_empty();
        for ((symbol, _), delta) in changes {
            if let Some(pending) = self.recovery.pending.get_mut(&symbol) {
                pending.start += delta;
                continue;
            }
            let before = match self.session.execution.symbols.get(&symbol) {
                Some(task) => task.baseline,
                None => self
                    .session
                    .basis
                    .as_ref()
                    .ok_or_else(|| runtime("缺少撤单前持仓"))?
                    .net(&symbol),
            };
            self.recovery
                .pending
                .insert(symbol, Pending::recorded(before + delta));
        }
        Ok(changed)
    }
    fn execution_orders(&self, only: Option<(&str, u64)>) -> HashMap<String, Vec<Evidence>> {
        let mut orders = HashMap::<String, Vec<Evidence>>::new();
        for (key, phase) in &self.session.execution.owned {
            if only.is_some_and(|(s, n)| key.0 != s || phase.phase != n) {
                continue;
            }
            if let Some(entity) = self.account.orders.get(key) {
                orders
                    .entry(key.0.clone())
                    .or_default()
                    .push(entity.read().evidence(key));
            }
        }
        for group in orders.values_mut() {
            group.sort_unstable_by(|a, b| a.1.cmp(&b.1));
        }
        orders
    }
    // 读仓失败只影响本品种的确认。成交证据和明确的策略错误仍应交付。
    pub(crate) fn settlement(
        &self,
        symbol: &str,
        rows: &[Evidence],
        phase_only: bool,
        degraded: bool,
    ) -> (f64, Option<u8>, crate::execution::Outcome) {
        let task = self.session.execution.symbols.get(symbol);
        let position = if degraded
            || self.interruption().is_some()
            || self.channels.blocked()
            || self.session.basis.as_ref().is_some_and(|b| b.degraded)
        {
            None
        } else {
            self.position_quantities(symbol).ok()
        };
        let net = position.map_or(f64::NAN, |p| p.0);
        let sides = position.map(|p| u8::from(p.1 > 0.) + u8::from(p.2 > 0.));
        let start = task.map_or(f64::NAN, |t| {
            if phase_only {
                t.phase_start
            } else {
                t.baseline
            }
        });
        let target = task.and_then(|t| t.goal());
        let mut outcome = crate::execution::outcome(start, net, target, rows);
        if let Some(t) = task.filter(|t| t.clear_sides || t.futures.is_some()) {
            outcome.5 &= position.is_some_and(|p| t.sides_reached(p));
        }
        (net, sides, outcome)
    }

    pub fn execution_outcome(&self, symbol: &str) -> (f64, Option<u8>, crate::execution::Outcome) {
        let phase = self
            .session
            .execution
            .symbols
            .get(symbol)
            .map_or(0, |t| t.phase);
        let rows = self
            .execution_orders(Some((symbol, phase)))
            .remove(symbol)
            .unwrap_or_default();
        self.settlement(symbol, &rows, true, false)
    }

    // 仅替换本轮有委托的品种。未终态由委托恢复负责，不能用旧的数量代替新证据。
    fn checkpoint(&mut self, symbol: &str, rows: &[Evidence], pending: bool) {
        self.recovery.resolved.remove(symbol);
        if pending {
            let start = self.session.execution.symbols[symbol].baseline;
            let orders = rows
                .iter()
                .map(|o| ((o.0.clone(), o.1.clone()), 0.))
                .collect();
            self.recovery
                .pending
                .insert(symbol.to_owned(), Pending { start, orders });
        } else {
            self.recovery.pending.remove(symbol);
        }
    }

    pub fn resolved_positions(&self) -> Positions {
        self.recovery
            .resolved
            .iter()
            .filter(|(symbol, qty)| {
                self.net(symbol)
                    .is_ok_and(|net| crate::execution::same(net, **qty))
            })
            .map(|(symbol, qty)| (symbol.clone(), *qty))
            .collect()
    }

    pub fn checkpoint_positions(&mut self) -> Positions {
        let mut positions = Positions::new();
        for (symbol, rows) in self.execution_orders(None) {
            let Some(task) = self.session.execution.symbols.get(&symbol) else {
                continue;
            };
            let expected = confirmed_position(task.baseline, &rows);
            self.checkpoint(&symbol, &rows, expected.is_some());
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
        // 一张缺明细的委托会阻止整户投影，但不影响其他品种的逐笔核对。
        let degraded = degraded && self.account.settled(None);
        symbols
            .into_iter()
            .map(|symbol| {
                let rows = orders.remove(&symbol).unwrap_or_default();
                let (net, _, mut outcome) = self.settlement(&symbol, &rows, false, degraded);
                if !rows.is_empty() {
                    self.checkpoint(&symbol, &rows, outcome.1 == Some(false));
                } else if let Some(qty) = self
                    .recovery
                    .resolved
                    .get(&symbol)
                    .copied()
                    .filter(|q| crate::execution::same(net, *q))
                {
                    outcome.0 = Some(qty);
                    outcome.1 = Some(true);
                }
                (net, outcome)
            })
            .collect()
    }
}
