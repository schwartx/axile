//! 撤单基准和持久化委托证据只参与核对，不再次入账。
use crate::{
    activity::terminal,
    execution::{confirmed_position, Evidence, Positions},
    resident::{runtime, Key, LedgerResult, Resident},
};
use std::collections::{BTreeMap, HashMap, VecDeque};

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

    pub(crate) fn pending_matches(&self, symbol: &str) -> bool {
        self.recovery.pending.get(symbol).is_none_or(|pending| {
            self.net(symbol)
                .is_ok_and(|actual| crate::execution::same(actual, pending.quantity(&self.account)))
        })
    }

    pub(crate) fn resolve(&mut self, degraded: bool) -> Positions {
        let mut remaining = Positions::new();
        let mut matched = Vec::new();
        for (symbol, pending) in &self.recovery.pending {
            let expected = pending.quantity(&self.account);
            match self.net(symbol) {
                Ok(actual) if !degraded && crate::execution::same(actual, expected) => {
                    // 预期值只核对，不用浮点加减的结果覆盖已确认的柜台数量。
                    matched.push((symbol.clone(), actual));
                }
                _ => {
                    remaining.insert(symbol.clone(), expected);
                }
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
// 原执行、算法、品种、最后确认的柜台审计游标。
pub type Origin = (String, String, String, u64);

pub struct Review {
    pub(crate) origin: Origin,
    missing: VecDeque<String>,
    queried: bool,
    start: Option<f64>,
    orders: BTreeMap<String, Evidence>,
}

fn index(rows: Vec<Evidence>) -> BTreeMap<String, Evidence> {
    rows.into_iter().map(|row| (row.1.clone(), row)).collect()
}
fn check_identity(a: &Evidence, b: &Evidence) -> LedgerResult<()> {
    if a.0 != b.0 || a.2 != b.2 || !crate::execution::same_fill(a.3, b.3) {
        return Err(runtime("恢复委托的品种、方向或数量不一致，已阻断本次下单"));
    }
    Ok(())
}

impl Review {
    pub fn new(
        origin: Origin,
        (start, rows): Basis,
        recorded: Option<Basis>,
        pending: BTreeMap<String, Option<Evidence>>,
    ) -> LedgerResult<Self> {
        let mut review = Self {
            origin,
            missing: VecDeque::new(),
            queried: false,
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
                    check_identity(order, &update)?;
                    if terminal(&update.5) && !terminal(&order.5) {
                        std::mem::swap(order, &mut update)
                    }
                    order.4 = order.4.max(update.4);
                }
            }
        }
        let mut missing = std::collections::BTreeSet::new();
        for (id, evidence) in pending {
            if let Some(row) = evidence {
                review.accept(row)?;
            } else {
                missing.insert(id);
            }
        }
        missing.extend(
            review
                .orders
                .values()
                .filter(|row| !terminal(&row.5))
                .map(|row| row.1.clone()),
        );
        review.missing.extend(missing);
        Ok(review)
    }

    fn accept(&mut self, mut row: Evidence) -> LedgerResult<f64> {
        if let Some(previous) = self.orders.get(&row.1) {
            check_identity(previous, &row)?;
            row.4 = row.4.max(previous.4);
        }
        let filled = row.4;
        self.orders.insert(row.1.clone(), row);
        Ok(filled)
    }

    // 一次只发一条查询或审计命令。收回回执后重新读取账本，迟到成交可以提高已知下限。
    pub(crate) fn next(&mut self, book: &mut Resident) -> LedgerResult<crate::engine::Action> {
        use crate::engine::Action;
        let symbol = self.origin.2.clone();
        let Some(id) = self.missing.front() else {
            let (expected, fills) = book.recover_orders(symbol, self)?;
            return Ok(Action::SaveReview(self.origin.clone(), expected, fills));
        };
        let key = (symbol, id.clone());
        let Some(order) = book.session.get(&key).filter(|o| o.terminal()) else {
            if !self.queried {
                self.queried = true;
                return Ok(Action::Reconcile(key));
            }
            return Err(runtime(format!(
                "上一轮委托 {id} 终态尚未确认，已阻断本次下单"
            )));
        };
        let filled = self.accept(order.evidence(&key))?;
        let mut row = order.terminal_row(&key, filled);
        drop(order);
        book.session
            .activity
            .enrich(std::slice::from_mut(&mut row), &book.account)?;
        self.missing.pop_front();
        self.queried = false;
        Ok(Action::SaveTerminal(self.origin.clone(), Box::new(row)))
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
    fn recover_orders(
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
    fn execution_orders(&self) -> HashMap<String, Vec<Evidence>> {
        let mut orders = HashMap::<String, Vec<Evidence>>::new();
        for key in self.session.execution.owned.keys() {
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
        degraded: bool,
    ) -> (f64, crate::execution::Outcome) {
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
        let start = task.map_or(f64::NAN, |t| t.baseline);
        let target = task.and_then(|t| t.goal());
        let mut outcome = crate::execution::outcome(start, net, target, rows);
        if let Some(t) = task.filter(|t| t.clear_sides || t.futures.is_some()) {
            outcome.5 &= position.is_some_and(|p| t.sides_reached(p));
        }
        (net, outcome)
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

    pub(crate) fn resolved_positions(&self) -> Positions {
        self.recovery
            .resolved
            .iter()
            .filter_map(|(symbol, qty)| {
                let net = self.net(symbol).ok()?;
                crate::execution::same(net, *qty).then(|| (symbol.clone(), net))
            })
            .collect()
    }

    // 柜台查询可能中断。只在全部品种已结束发送后冻结恢复依据，不占用同阶段其他开仓的额度。
    pub(crate) fn checkpoint_positions(&mut self) {
        for (symbol, rows) in self.execution_orders() {
            if let Some(task) = self.session.execution.symbols.get(&symbol) {
                let terminal = confirmed_position(task.baseline, &rows).is_some();
                self.checkpoint(&symbol, &rows, terminal);
            }
        }
    }

    pub(crate) fn finish_phase(&mut self, degraded: bool) {
        let degraded = degraded && self.account.settled(None);
        for (symbol, rows) in self.execution_orders() {
            let (_, outcome) = self.settlement(&symbol, &rows, degraded);
            self.checkpoint(&symbol, &rows, outcome.1 == Some(false));
        }
    }
}
