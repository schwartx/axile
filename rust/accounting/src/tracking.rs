//! 算法作用域仅引用已接受的回报。即使连接历史淘汰，正在执行的订单仍可核对。
use crate::activity::Shared;
use crate::activity::{Order, OrderRow, TradeRow};
use crate::execution::{confirmed_position, same};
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
        (self.key.0.clone(), self.key.1.clone(), f.0.clone(), f.1.clone(), f.2, f.3, f.4.clone(), o.effective())
    }

    fn row(&self, position: bool) -> OrderRow {
        let o = self.order.read();
        let mut row = o.row(&self.key);
        let traded = o.traded();
        if position {
            row.1 .5 = crate::execution::filled_quantity(o.fields.2, o.fields.5, traded);
        }
        if row.1 .6 <= 0. && traded > 0. && same(row.1 .5, traded) {
            row.1 .6 = o
                .fills
                .iter()
                .map(|(_, t)| {
                    let t = t.read();
                    t.fields.2 * t.fields.3
                })
                .sum::<f64>()
                / traded;
        }
        row
    }
}

#[derive(Default)]
pub struct Scope {
    ids: Vec<String>,
    entries: HashMap<String, Entry>,
    early_orders: Vec<(Vec<String>, Key, Shared<Order>)>,
    simulation: Option<Box<Account>>,
}

impl Scope {
    pub fn buffer_order(&mut self, ids: Vec<String>, row: OrderRow) -> LedgerResult<()> {
        let key = row.0.clone();
        let order = self.simulation.get_or_insert_with(Default::default).simulated_order(row)?;
        self.early_orders.push((ids, key, order));
        Ok(())
    }
    pub fn absorb(&mut self, id: &str, ids: Vec<String>) -> Option<OrderRow> {
        self.early_orders.retain(|(keys, _, _)| !keys.iter().any(|k| ids.contains(k)));
        self.entries.get(id).filter(|e| e.order.read().terminal()).map(|e| e.row(false))
    }
    pub fn snapshot(&self, start: f64) -> (Option<f64>, Vec<Checkpoint>) {
        let rows: Vec<_> = self
            .ids
            .iter()
            .map(|id| self.entries[id].checkpoint())
            .collect();
        let expected = if rows.iter().any(|r| r.7 > 0.) {
            confirmed_position(start, self.evidence(&HashSet::new()), Vec::new())
        } else {
            None
        };
        (expected, rows)
    }
    pub fn early_terminal(&self, symbol: &str, id: &str) -> Option<OrderRow> {
        self.early_orders.iter().rev().find_map(|(keys, key, order)| {
            let o = order.read();
            (key.0 == symbol && keys.iter().any(|k| k == id) && o.terminal()).then(|| o.row(key))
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
            self.entries.insert(key.1.clone(), Entry { key, order, done: false, saved: 0 });
        }
        Ok(())
    }

    pub fn link(&mut self, book: &Resident, key: Key) -> LedgerResult<OrderRow> {
        let order = book.session.reference(&key)
            .ok_or_else(|| crate::resident::runtime("委托尚未被账户账本接纳"))?;
        let id = key.1.clone();
        self.put(key, order)?;
        Ok(self.entries[&id].row(false))
    }

    // 跟踪器只消费一次可交付的终态。先到成交和迟到修正都由同一委托持有。
    pub fn consume_terminal(&mut self, book: &Resident, key: Key) -> Option<OrderRow> {
        let entry = self.entries.get_mut(&key.1)?;
        if entry.done || entry.key != key || !book.account.order_ready(&key)
            || !book.account.orders.get(&key)?.same(&entry.order)
        {
            return None;
        }
        entry.done = true;
        Some(entry.row(false))
    }

    pub fn simulate_order(&mut self, row: OrderRow) -> LedgerResult<OrderRow> {
        let key = row.0.clone();
        let order = self.simulation.get_or_insert_with(Default::default).simulated_order(row)?;
        self.put(key.clone(), order)?;
        Ok(self.entries[&key.1].row(false))
    }

    pub fn simulate_trade(&mut self, row: TradeRow) -> bool {
        self.simulation.get_or_insert_with(Default::default).simulated_trade(row)
    }

    pub fn terminal_for_fill(&self, key: Key) -> Option<OrderRow> {
        self.entries.get(&key.1)
            .filter(|e| !e.done && e.key.0 == key.0 && e.order.read().terminal())
            .map(|e| e.row(false))
    }

    pub fn complete(&mut self, id: &str) {
        if let Some(e) = self.entries.get_mut(id) {
            e.done = e.order.read().terminal();
        }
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
    pub fn get(&self, id: &str, position: bool) -> Option<OrderRow> {
        self.entries.get(id).map(|e| e.row(position))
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
                let e = &self.entries[*id];
                {
                    let o = e.order.read();
                    e.done
                        && o.fields.5
                            - o.fills
                                .iter()
                                .map(|(_, t)| t.read())
                                .filter(|t| t.fields.3 > 0.)
                                .map(|t| t.fields.2)
                                .sum::<f64>()
                            > 1e-9
                }
            })
            .cloned()
            .collect()
    }
    pub fn trades(&self, id: Option<&str>) -> Vec<TradeRow> {
        self.ids
            .iter()
            .filter(|k| id.is_none_or(|s| s == k.as_str()))
            .flat_map(|id| {
                self.entries[id]
                    .order
                    .read()
                    .fills
                    .iter()
                    .filter_map(|(key, t)| {
                        let t = t.read();
                        if t.booked && t.fields.3 == 0. {
                            return None;
                        }
                        let mut row = t.row(key);
                        row.1 .0.clone_from(id);
                        Some(row)
                    })
                    .collect::<Vec<_>>()
            })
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

    pub fn outcome(&self, start: f64, final_qty: f64, target: f64) -> crate::execution::Outcome {
        crate::execution::outcome(
            start,
            final_qty,
            target,
            self.evidence(&HashSet::new()),
            Vec::new(),
            self.entries
                .values()
                .any(|e| !e.order.read().fills.is_empty()),
        )
    }

    pub fn position(
        &self,
        start: Option<f64>,
        current: f64,
        buy: bool,
        detail: bool,
        skip: HashSet<String>,
    ) -> Option<f64> {
        let Some(start) = start else {
            return Some(current);
        };
        let evidence = self.evidence(&skip);
        if evidence.iter().all(|row| row.4 == 0.) {
            return Some(current);
        }
        let expected = confirmed_position(start, evidence, vec![])?;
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
