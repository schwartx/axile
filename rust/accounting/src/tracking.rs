//! 算法作用域仅引用已接受的回报。即使连接历史淘汰，正在执行的订单仍可核对。
use crate::activity::Shared;
use crate::activity::{Order, OrderRow, TradeRow};
use crate::execution::{confirmed_position, same, same_fill};
use crate::resident::{Key, LedgerResult, Resident};
use crate::Account;

pub type Checkpoint = (String, String, String, String, f64, f64, String, f64);
use std::collections::{HashMap, HashSet};

struct Entry {
    key: Key,
    order: Shared<Order>,
    done: bool,
    saved: u64,
}
impl Entry {
    fn checkpoint(&self) -> Checkpoint {
        let o = self.order.read();
        let f = &o.fields;
        (
            self.key.0.clone(),
            self.key.1.clone(),
            f.0.clone(),
            f.1.clone(),
            f.2,
            f.3,
            f.4.clone(),
            o.effective(),
        )
    }

    fn row(&self) -> OrderRow {
        let o = self.order.read();
        let mut row = o.row(&self.key);
        if row.1 .6 <= 0. {
            if let Some(avg) = crate::activity::average(o.priced_fills(), row.1 .5) {
                row.1 .6 = avg;
            }
        }
        row
    }
}

#[derive(Default)]
pub struct Scope {
    // 每个算法腿的起点只在首次读仓时确定，和整轮执行的基准分别用于核对。
    start: Option<f64>,
    ids: Vec<String>,
    entries: HashMap<String, Entry>,
    early_orders: Vec<(Vec<String>, Key, Shared<Order>)>,
    simulation: Option<Box<Account>>,
}

impl Resident {
    pub fn order_scope(
        &self,
        symbol: &str,
        execution: &str,
    ) -> LedgerResult<(Option<crate::resident::PositionQuantities>, Scope)> {
        let position = self.execution_position(symbol, Some(execution))?;
        Ok((position, Scope::new(position.map(|p| p.0))))
    }
}

impl Scope {
    pub fn new(start: Option<f64>) -> Self {
        Self {
            start,
            ..Self::default()
        }
    }
    pub fn start(&self) -> Option<f64> {
        self.start
    }
    pub fn buffer_order(&mut self, ids: Vec<String>, row: OrderRow) -> LedgerResult<()> {
        let key = row.0.clone();
        let order = self
            .simulation
            .get_or_insert_with(Default::default)
            .simulated_order(row)?;
        self.early_orders.push((ids, key, order));
        Ok(())
    }
    pub fn absorb(&mut self, id: &str, ids: Vec<String>) -> LedgerResult<Option<OrderRow>> {
        let Some(entry) = self.entries.get(id) else {
            return Ok(None);
        };
        let book = self.simulation.as_mut().unwrap();
        for (keys, key, _) in &self.early_orders {
            if key.0 == entry.key.0 && keys.iter().any(|k| ids.contains(k)) {
                book.bind_alias(key, &entry.key)?;
            }
        }
        for alias in &ids {
            book.bind_alias(&(entry.key.0.clone(), alias.clone()), &entry.key)?;
        }
        self.early_orders
            .retain(|(keys, key, _)| key.0 != entry.key.0 || !keys.iter().any(|k| ids.contains(k)));
        let terminal = entry.order.read().terminal();
        Ok(terminal.then(|| entry.row()))
    }
    pub fn snapshot(&self) -> (Option<f64>, Option<f64>, Vec<Checkpoint>) {
        let rows: Vec<_> = self
            .ids
            .iter()
            .map(|id| self.entries[id].checkpoint())
            .collect();
        let expected = if rows.iter().any(|r| r.7 > 0.) {
            self.start
                .and_then(|start| confirmed_position(start, &self.evidence(&HashSet::new())))
        } else {
            None
        };
        (self.start, expected, rows)
    }
    pub fn early_terminal(&self, symbol: &str, id: &str) -> Option<OrderRow> {
        self.early_orders
            .iter()
            .rev()
            .find_map(|(keys, key, order)| {
                let o = order.read();
                (key.0 == symbol && keys.iter().any(|k| k == id) && o.terminal())
                    .then(|| o.row(key))
            })
    }
    pub fn checkpoint(&self, terminal: bool, refresh: bool) -> Vec<(u64, Checkpoint)> {
        self.ids
            .iter()
            .filter_map(|id| {
                let e = &self.entries[id];
                let version = e.order.read().revision;
                ((version != e.saved || (refresh && !e.done))
                    && (!terminal || e.order.read().terminal()))
                .then(|| (version, e.checkpoint()))
            })
            .collect()
    }
    pub fn acknowledge(&mut self, versions: Vec<(String, u64)>) {
        for (id, version) in versions {
            if let Some(e) = self.entries.get_mut(&id) {
                e.saved = version;
            }
        }
    }

    fn put(&mut self, key: Key, order: Shared<Order>) -> LedgerResult<()> {
        if let Some(e) = self.entries.get(&key.1) {
            if e.key != key || !e.order.same(&order) {
                return Err(crate::resident::runtime("跟踪委托身份已变化，停止执行"));
            }
        } else {
            self.ids.push(key.1.clone());
            self.entries.insert(
                key.1.clone(),
                Entry {
                    key,
                    order,
                    done: false,
                    saved: 0,
                },
            );
        }
        Ok(())
    }

    pub fn link(&mut self, book: &Resident, key: Key) -> LedgerResult<bool> {
        let order = book
            .session
            .reference(&key)
            .ok_or_else(|| crate::resident::runtime("委托尚未被账户账本接纳"))?;
        let terminal = order.read().terminal();
        self.put(key, order)?;
        Ok(terminal)
    }

    // 跟踪器只消费一次可交付的终态。先到成交和迟到修正都由同一委托持有。
    pub fn consume_terminal(
        &mut self,
        book: Option<&Resident>,
        key: Key,
    ) -> Option<(OrderRow, f64)> {
        let entry = self.entries.get_mut(&key.1)?;
        if entry.done || entry.key != key || !entry.order.read().terminal() {
            return None;
        }
        if let Some(book) = book {
            if !book.account.order_ready(&key) || !book.account.orders.get(&key)?.same(&entry.order)
            {
                return None;
            }
        }
        entry.done = true;
        Some((entry.row(), entry.order.read().remaining()))
    }

    pub fn open_ids(&self, book: &Resident) -> HashSet<String> {
        self.entries
            .values()
            .filter(|e| {
                !e.done
                    && !book.session.missing(&e.key)
                    && !e.order.read().terminal()
                    && book
                        .session
                        .reference(&e.key)
                        .is_some_and(|o| o.same(&e.order))
            })
            .map(|e| e.key.1.clone())
            .collect()
    }

    pub fn count(&self, done: bool) -> usize {
        self.entries.values().filter(|e| e.done == done).count()
    }

    pub fn orders(&self) -> Vec<OrderRow> {
        [true, false]
            .into_iter()
            .flat_map(|done| {
                self.ids
                    .iter()
                    .map(|id| &self.entries[id])
                    .filter(move |e| e.done == done)
            })
            .map(|e| e.row())
            .collect()
    }

    pub fn summary(&self) -> ([usize; 9], f64) {
        let mut counts = [0; 9];
        let mut filled = 0.;
        for entry in self.entries.values() {
            let order = entry.order.read();
            counts[0] += 1;
            counts[if entry.done { 2 } else { 1 }] += 1;
            filled += order.effective();
            match order.fields.4.as_str() {
                "已成交" => counts[4] += 1,
                "已撤销" => counts[5] += 1,
                "已拒绝" => counts[6] += 1,
                "已过期" => counts[7] += 1,
                "部分成交" => {
                    counts[3] += 1;
                    counts[8] += 1;
                }
                "待成交" | "已报" => counts[3] += 1,
                _ => {}
            }
        }
        (counts, filled)
    }

    pub fn simulate_order(&mut self, row: OrderRow) -> LedgerResult<OrderRow> {
        let key = row.0.clone();
        let order = self
            .simulation
            .get_or_insert_with(Default::default)
            .simulated_order(row)?;
        self.put(key.clone(), order)?;
        Ok(self.entries[&key.1].row())
    }

    pub fn simulate_trade(&mut self, row: TradeRow) -> bool {
        self.simulation
            .get_or_insert_with(Default::default)
            .simulated_trade(row)
    }

    pub fn resolve(&self, ids: Vec<String>) -> LedgerResult<Option<String>> {
        if let Some(id) = ids
            .iter()
            .find(|id| self.entries.get(*id).is_some_and(|e| !e.done))
        {
            return Ok(Some(id.clone()));
        }
        if ids.is_empty() {
            return Ok(None);
        }
        {
            for id in &self.ids {
                let e = &self.entries[id];
                if e.done {
                    continue;
                }
                let attrs = crate::activity::attributes(&e.order.read().extra.0)?;
                for field in ["cl_ord_id", "exchange_order_id"] {
                    if let Some(value) = attrs.get(field).filter(|v| !v.is_null()) {
                        let alias = value
                            .as_str()
                            .map(str::to_owned)
                            .unwrap_or_else(|| value.to_string());
                        if ids.contains(&alias) {
                            return Ok(Some(id.clone()));
                        }
                    }
                }
            }
        }
        Ok(None)
    }
    pub fn contains(&self, id: &str, done: bool) -> bool {
        self.entries.get(id).is_some_and(|e| e.done == done)
    }
    pub fn ids(&self, done: bool) -> Vec<String> {
        self.ids
            .iter()
            .filter(|id| self.entries[*id].done == done)
            .cloned()
            .collect()
    }
    pub fn get(&self, id: &str) -> Option<OrderRow> {
        self.entries.get(id).map(|e| e.row())
    }
    pub fn remaining(&self, id: &str) -> f64 {
        self.entries
            .get(id)
            .map_or(0., |e| e.order.read().remaining())
    }
    pub fn missing(&self) -> Vec<String> {
        self.ids
            .iter()
            .filter(|id| {
                let o = self.entries[*id].order.read();
                let priced = o.priced_fills().0;
                o.terminal() && o.fields.5 > priced && !same_fill(o.fields.5, priced)
            })
            .cloned()
            .collect()
    }
    pub fn trades(&self, id: Option<&str>) -> Vec<TradeRow> {
        self.ids
            .iter()
            .filter(|k| id.is_none_or(|s| s == k.as_str()))
            .flat_map(|id| self.entries[id].order.read().trades())
            .collect()
    }
    fn evidence(&self, skip: &HashSet<String>) -> Vec<crate::execution::Evidence> {
        let mut evidence = Vec::new();
        for id in &self.ids {
            if skip.contains(id) {
                continue;
            }
            let e = &self.entries[id];
            evidence.push(e.order.read().evidence(&e.key));
        }
        evidence
    }

    pub fn outcome(&self, final_qty: f64, target: f64) -> crate::execution::Outcome {
        crate::execution::outcome(
            self.start.unwrap_or(f64::NAN),
            final_qty,
            Some(target),
            &self.evidence(&HashSet::new()),
        )
    }

    pub(crate) fn before_split(&self, net: f64, children: &HashSet<String>) -> LedgerResult<f64> {
        // 本腿的分单已分配额度；从当前净仓扣回其逐笔，只与此前各腿的证据比较。
        children.iter().try_fold(net, |qty, id| {
            let entry = self
                .entries
                .get(id)
                .ok_or_else(|| crate::resident::runtime("分单不属于当前算法"))?;
            let order = entry.order.read();
            Ok(qty - order.signed(order.traded()))
        })
    }

    pub fn position(
        &self,
        current: f64,
        buy: bool,
        detail: bool,
        skip: HashSet<String>,
    ) -> Option<f64> {
        let Some(start) = self.start else {
            return Some(current);
        };
        let evidence = self.evidence(&skip);
        if evidence.iter().all(|row| row.4 == 0.) {
            return Some(current);
        }
        let expected = confirmed_position(start, &evidence)?;
        if detail && !same(expected, current) {
            return None;
        }
        Some(if buy {
            current.max(expected)
        } else {
            current.min(expected)
        })
    }
}
