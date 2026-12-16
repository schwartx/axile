//! 算法作用域仅引用已接受的回报。即使连接历史淘汰，正在执行的订单仍可核对。
use crate::activity::{Order, OrderRow, Trade, TradeRow};
use crate::execution::{confirmed_position, same};
use crate::resident::{Key, LedgerResult, Resident};
use crate::session::FillKey;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

struct Entry {
    key: Key,
    order: Arc<Order>,
    created: String,
    trades: Vec<(FillKey, Arc<Trade>)>,
    done: bool,
    version: u64,
    saved: u64,
}

impl Entry {
    fn traded(&self) -> f64 {
        self.trades.iter().map(|(_, t)| t.fields.2).sum()
    }
    fn filled(&self) -> f64 {
        self.order.fields.5.max(self.traded())
    }
    fn row(&self, position: bool) -> OrderRow {
        let mut row = self.order.row(&self.key);
        let fields = &mut row.1;
        fields.7.clone_from(&self.created);
        if position {
            fields.5 = self.filled();
        }
        let traded = self.traded();
        if fields.6 <= 0. && traded > 0. && fields.5 == traded {
            fields.6 = self
                .trades
                .iter()
                .map(|(_, t)| t.fields.2 * t.fields.3)
                .sum::<f64>()
                / traded;
        }
        row
    }

    fn attach(&mut self, key: FillKey, trade: Arc<Trade>) -> bool {
        let identity = key.3.trim();
        if self.trades.iter().any(|(k, t)| {
            if !identity.is_empty() && !k.3.trim().is_empty() {
                identity == k.3.trim() && key.1 == k.1 && key.2 == k.2
            } else {
                t.fields.1 == trade.fields.1
                    && t.fields.2 == trade.fields.2
                    && t.fields.3 == trade.fields.3
            }
        }) {
            return false;
        }
        self.trades.push((key, trade));
        self.version += 1;
        true
    }
}

#[derive(Default)]
pub struct Scope {
    ids: Vec<String>,
    entries: HashMap<String, Entry>,
    early_orders: Vec<(Vec<String>, OrderRow)>,
    early_trades: Vec<(Vec<String>, TradeRow)>,
}

fn take_matching<T>(rows: &mut Vec<(Vec<String>, T)>, ids: &[String]) -> Vec<T> {
    rows.extract_if(.., |(keys, _)| keys.iter().any(|key| ids.contains(key)))
        .map(|(_, row)| row)
        .collect()
}

impl Scope {
    pub fn buffer_order(&mut self, ids: Vec<String>, row: OrderRow) {
        self.early_orders.push((ids, row));
    }
    pub fn buffer_trade(&mut self, ids: Vec<String>, row: TradeRow) {
        self.early_trades.push((ids, row));
    }
    pub fn absorb(
        &mut self,
        id: &str,
        ids: Vec<String>,
        book: Option<&Resident>,
    ) -> LedgerResult<Option<OrderRow>> {
        for row in take_matching(&mut self.early_trades, &ids) {
            if book
                .and_then(|b| self.link_fill(b, id, row.0.clone()))
                .is_none()
            {
                self.fill(id, row);
            }
        }
        for mut row in take_matching(&mut self.early_orders, &ids) {
            if !book.is_some_and(|b| self.link(b, row.0.clone(), id.into())) {
                row.0 .1 = id.into();
                self.observe(row)?;
            }
        }
        Ok(self
            .entries
            .get(id)
            .filter(|e| e.order.terminal())
            .map(|e| e.row(false)))
    }
    pub fn snapshot(&self, start: f64) -> (Option<f64>, Vec<OrderRow>) {
        let rows: Vec<_> = self
            .ids
            .iter()
            .map(|id| self.entries[id].row(true))
            .collect();
        let expected = if rows.iter().any(|r| r.1 .5 > 0.) {
            confirmed_position(start, self.evidence(&HashSet::new()), Vec::new())
        } else {
            None
        };
        (expected, rows)
    }
    pub fn reconcile(
        &mut self,
        book: &Resident,
        key: Key,
        since: u64,
        keys: Vec<FillKey>,
    ) -> Vec<usize> {
        let Some(entry) = self.entries.get_mut(&key.1) else {
            return (0..keys.len()).collect();
        };
        let mut missing = Vec::new();
        for (index, k) in keys.into_iter().enumerate() {
            if let Some(t) = book.session.activity.reference(&k) {
                entry.attach(k, t);
            } else {
                missing.push(index)
            }
        }
        for (k, t) in book.session.activity.fills_since(&key, since) {
            entry.attach(k, t);
        }
        missing
    }
    pub fn early_terminal(&self, symbol: &str, id: &str) -> Option<OrderRow> {
        self.early_orders
            .iter()
            .rev()
            .find(|(keys, row)| {
                keys.iter().any(|key| key == id)
                    && row.0 .0 == symbol
                    && crate::activity::terminal(&row.1 .4)
            })
            .map(|(_, row)| row.clone())
    }
    pub fn checkpoint(&self, terminal: bool, refresh: bool) -> Vec<(u64, OrderRow)> {
        self.ids
            .iter()
            .filter_map(|id| {
                let e = &self.entries[id];
                ((e.version != e.saved || (refresh && !e.done))
                    && (!terminal || e.order.terminal()))
                .then(|| (e.version, e.row(true)))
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

    fn put(&mut self, key: Key, order: Arc<Order>) {
        if let Some(row) = self.entries.get_mut(&key.1) {
            if order.fields.5 >= row.order.fields.5 && (!row.order.terminal() || order.terminal()) {
                row.order = order;
                row.version += 1;
            }
        } else {
            self.ids.push(key.1.clone());
            self.entries.insert(
                key.1.clone(),
                Entry {
                    key,
                    created: order.fields.7.clone(),
                    order,
                    trades: Vec::new(),
                    done: false,
                    version: 1,
                    saved: 0,
                },
            );
        }
    }

    pub fn link(&mut self, book: &Resident, key: Key, id: String) -> bool {
        let Some(order) = book.session.reference(&key) else {
            return false;
        };
        self.put((key.0, id), order);
        true
    }

    pub fn observe(&mut self, (key, mut fields, extra): OrderRow) -> LedgerResult<()> {
        let old = self.entries.get(&key.1).map(|e| e.order.as_ref());
        if let Some(old) = old {
            if fields.5 < old.fields.5 {
                fields.5 = old.fields.5;
                fields.6 = old.fields.6;
            }
        }
        let order = Order::merge(old, fields, extra)?;
        self.put(key, Arc::new(order));
        Ok(())
    }

    pub fn link_fill(&mut self, book: &Resident, id: &str, key: FillKey) -> Option<bool> {
        let trade = book.session.activity.reference(&key)?;
        Some(self.entries.get_mut(id)?.attach(key, trade))
    }
    pub fn fill(&mut self, id: &str, (key, fields, extra): TradeRow) -> bool {
        self.entries.get_mut(id).is_some_and(|e| {
            e.attach(
                key,
                Arc::new(Trade {
                    fields,
                    extra,
                    version: 0,
                }),
            )
        })
    }

    pub fn complete(&mut self, id: &str) {
        if let Some(e) = self.entries.get_mut(id) {
            e.done = e.order.terminal();
        }
    }

    pub fn resolve(&self, ids: Vec<String>, trade: bool) -> LedgerResult<Option<String>> {
        if let Some(id) = ids
            .iter()
            .find(|id| self.entries.get(*id).is_some_and(|e| trade || !e.done))
        {
            return Ok(Some(id.clone()));
        }
        if ids.is_empty() {
            return Ok(None);
        }
        for done in [false, true] {
            if done && !trade {
                break;
            }
            for id in &self.ids {
                let e = &self.entries[id];
                if e.done != done {
                    continue;
                }
                let attrs = crate::activity::attributes(&e.order.extra.0)?;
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
    pub fn filled(&self, id: &str) -> f64 {
        self.entries.get(id).map_or(0., Entry::filled)
    }
    pub fn remaining(&self, id: &str) -> f64 {
        self.entries
            .get(id)
            .map_or(0., |e| (e.order.fields.2 - e.filled()).max(0.))
    }
    pub fn missing(&self) -> Vec<String> {
        self.ids
            .iter()
            .filter(|id| {
                let e = &self.entries[*id];
                e.done && e.order.fields.5 - e.traded() > 1e-9
            })
            .cloned()
            .collect()
    }
    pub fn trades(&self, id: Option<&str>) -> Vec<TradeRow> {
        self.ids
            .iter()
            .filter(|k| id.is_none_or(|s| s == k.as_str()))
            .flat_map(|id| {
                self.entries[id].trades.iter().map(move |(key, t)| {
                    let mut row = t.row(key);
                    row.1 .0.clone_from(id);
                    row
                })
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
            let f = &e.order.fields;
            evidence.push((
                e.key.0.clone(),
                id.clone(),
                f.0.clone(),
                f.2,
                e.filled(),
                f.4.clone(),
            ));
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
            self.entries.values().any(|e| !e.trades.is_empty()),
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
