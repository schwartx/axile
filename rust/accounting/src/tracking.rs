//! 算法作用域仅引用已接受的回报。即使连接历史淘汰，正在执行的订单仍可核对。
use crate::activity::Shared;
use crate::activity::{Order, OrderRow, Trade, TradeRow};
use crate::execution::{confirmed_position, same};
use crate::resident::{Key, LedgerResult, Resident};
use crate::session::FillKey;
use std::collections::{HashMap, HashSet};

struct Entry {
    key: Key,
    order: Shared<Order>,
    done: bool,
    saved: u64,
}
impl Entry {
    fn row(&self, position: bool) -> OrderRow {
        let o = self.order.read();
        let mut row = o.row(&self.key);
        let traded = o.traded();
        if position {
            row.1 .5 = o.effective();
        }
        if row.1 .6 <= 0. && traded > 0. && row.1 .5 == traded {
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
    fn attach(&self, key: FillKey, trade: Shared<Trade>) -> bool {
        self.order.write().attach(key, trade)
    }
}

enum Early<K, T, R> {
    Linked(K, Shared<T>),
    // 仿真没有连接账本，注册前仅有撮合器给出的事件。
    Event(R),
}
#[derive(Default)]
pub struct Scope {
    ids: Vec<String>,
    entries: HashMap<String, Entry>,
    early_orders: Vec<(Vec<String>, Early<Key, Order, OrderRow>)>,
    early_trades: Vec<(Vec<String>, Early<FillKey, Trade, TradeRow>)>,
}

fn take_matching<T>(rows: &mut Vec<(Vec<String>, T)>, ids: &[String]) -> Vec<T> {
    rows.extract_if(.., |(keys, _)| keys.iter().any(|key| ids.contains(key)))
        .map(|(_, row)| row)
        .collect()
}

impl Scope {
    pub fn buffer_link(&mut self, book: &Resident, ids: Vec<String>, key: Key) -> bool {
        let Some(order) = book.session.reference(&key) else {
            return false;
        };
        self.early_orders.push((ids, Early::Linked(key, order)));
        true
    }
    pub fn buffer_fill(&mut self, book: &Resident, ids: Vec<String>, key: FillKey) -> bool {
        let Some(t) = book.session.activity.reference(&key) else {
            return false;
        };
        self.early_trades.push((ids, Early::Linked(key, t)));
        true
    }
    pub fn buffer_order(&mut self, ids: Vec<String>, row: OrderRow) {
        self.early_orders.push((ids, Early::Event(row)));
    }
    pub fn buffer_trade(&mut self, ids: Vec<String>, row: TradeRow) {
        self.early_trades.push((ids, Early::Event(row)));
    }
    pub fn absorb(&mut self, id: &str, ids: Vec<String>) -> LedgerResult<Option<OrderRow>> {
        for event in take_matching(&mut self.early_orders, &ids) {
            match event {
                Early::Linked(key, o) => self.put((key.0, id.into()), o),
                Early::Event(mut row) => {
                    row.0 .1 = id.into();
                    self.observe(row)?;
                }
            }
        }
        for event in take_matching(&mut self.early_trades, &ids) {
            match event {
                Early::Linked(key, t) => {
                    if let Some(e) = self.entries.get(id) {
                        e.attach(key, t);
                    }
                }
                Early::Event(row) => {
                    self.fill(id, row);
                }
            }
        }
        Ok(self
            .entries
            .get(id)
            .filter(|e| e.order.read().terminal())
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
        self.early_orders.iter().rev().find_map(|(keys, event)| {
            if !keys.iter().any(|k| k == id) {
                return None;
            }
            match event {
                Early::Linked(key, o) => {
                    let o = o.read();
                    (key.0 == symbol && o.terminal()).then(|| o.row(key))
                }
                Early::Event(row) => (row.0 .0 == symbol && crate::activity::terminal(&row.1 .4))
                    .then(|| row.clone()),
            }
        })
    }
    pub fn checkpoint(&self, terminal: bool, refresh: bool) -> Vec<(u64, OrderRow)> {
        self.ids
            .iter()
            .filter_map(|id| {
                let e = &self.entries[id];
                let version = e.order.read().revision;
                ((version != e.saved || (refresh && !e.done))
                    && (!terminal || e.order.read().terminal()))
                .then(|| (version, e.row(true)))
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

    fn put(&mut self, key: Key, order: Shared<Order>) {
        if let Some(e) = self.entries.get_mut(&key.1) {
            if !e.order.same(&order) {
                let previous = e.order.read();
                if order.read().fields.5 < previous.fields.5
                    || (previous.terminal() && !order.read().terminal())
                {
                    return;
                }
                for (k, t) in &previous.fills {
                    order.write().attach(k.clone(), t.clone());
                }
                drop(previous);
                e.order = order;
                e.saved = 0;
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
    }
    pub fn link(&mut self, book: &Resident, key: Key, id: String) -> bool {
        let Some(order) = book.session.reference(&key) else {
            return false;
        };
        self.put((key.0, id), order);
        true
    }

    pub fn observe(&mut self, (key, mut fields, extra): OrderRow) -> LedgerResult<()> {
        let entity = self
            .entries
            .get(&key.1)
            .map(|e| e.order.clone())
            .unwrap_or_default();
        {
            let mut old = entity.write();
            if old.reported || (old.terminal() && !crate::activity::terminal(&fields.4)) {
                return Ok(());
            }
            if fields.5 < old.fields.5 {
                fields.5 = old.fields.5;
                fields.6 = old.fields.6;
            }
            let next = Order::merge((old.revision > 0).then_some(&*old), fields, extra)?;
            old.update(next);
        }
        self.put(key, entity);
        Ok(())
    }

    pub fn link_fill(&mut self, book: &Resident, id: &str, key: FillKey) -> Option<bool> {
        let trade = book.session.activity.reference(&key)?;
        let e = self.entries.get(id)?;
        e.attach(key, trade);
        Some(true)
    }
    pub fn fill(&mut self, id: &str, (key, fields, extra): TradeRow) -> bool {
        self.entries.get_mut(id).is_some_and(|e| {
            e.attach(
                key,
                Shared::new(Trade {
                    booked: false,
                    delivered: false,
                    fields,
                    extra,
                    version: 0,
                }),
            )
        })
    }

    pub fn complete(&mut self, id: &str) {
        if let Some(e) = self.entries.get_mut(id) {
            e.done = e.order.read().terminal();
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
