//! 连接级历史。实时回报和历史视图共享可更新的实体，单独查询历史不参与记账。
use crate::resident::{invalid, Key, LedgerResult};
use crate::session::{Fields, Fill, FillKey};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::hash::Hash;
use std::sync::{Arc, RwLock, RwLockReadGuard, RwLockWriteGuard};

// 连接、历史窗口和算法的生命周期不同，更新实体时不替换句柄。
pub struct Shared<T>(Arc<RwLock<T>>);
impl<T> Clone for Shared<T> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}
impl<T> Shared<T> {
    pub fn new(value: T) -> Self {
        Self(Arc::new(RwLock::new(value)))
    }
    pub fn read(&self) -> RwLockReadGuard<'_, T> {
        self.0.read().unwrap()
    }
    pub fn write(&self) -> RwLockWriteGuard<'_, T> {
        self.0.write().unwrap()
    }
    pub fn same(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}
impl<T: Default> Default for Shared<T> {
    fn default() -> Self {
        Self::new(T::default())
    }
}

pub const LIMIT: usize = 2000;
pub type Extra = (String, Option<String>);
pub type OrderRow = (Key, Fields, Extra);
pub type TradeRow = (FillKey, Fill, Extra);
pub type Failure = (
    String,
    String,
    String,
    String,
    Option<String>,
    String,
    String,
);
pub type Query = (String, Vec<String>, String);

pub struct Recent<K, V> {
    seq: u64,
    keys: BTreeMap<u64, K>,
    rows: HashMap<K, (u64, V)>,
}

impl<K, V> Default for Recent<K, V> {
    fn default() -> Self {
        Self {
            seq: 0,
            keys: BTreeMap::new(),
            rows: HashMap::new(),
        }
    }
}

impl<K: Clone + Hash + Eq, V> Recent<K, V> {
    pub fn get(&self, key: &K) -> Option<&V> {
        self.rows.get(key).map(|(_, v)| v)
    }

    pub fn iter(&self) -> impl Iterator<Item = (&K, &V)> {
        self.keys.values().map(|k| (k, &self.rows[k].1))
    }

    pub fn put(&mut self, key: K, value: V, limit: usize) -> bool {
        self.seq += 1;
        if let Some((old, _)) = self.rows.insert(key.clone(), (self.seq, value)) {
            self.keys.remove(&old);
        }
        self.keys.insert(self.seq, key);
        if self.keys.len() <= limit {
            return false;
        }
        let (_, key) = self.keys.pop_first().unwrap();
        self.rows.remove(&key);
        true
    }
}

type Attributes = Map<String, Value>;

pub(crate) fn attributes(raw: &str) -> LedgerResult<Attributes> {
    serde_json::from_str(raw).map_err(|e| invalid(e.to_string()))
}

fn merge_extra(
    old: &Extra,
    incoming: Extra,
    changed: bool,
    trade: bool,
    priced: bool,
) -> LedgerResult<Extra> {
    let mut result = attributes(&old.0)?;
    let delta = attributes(&incoming.0)?;
    if changed {
        result.remove("avg_price_source");
        for name in ["filled_amount", "cum_quote"] {
            result.remove(name);
            if let Some(raw) = result
                .get_mut("raw_order_data")
                .and_then(Value::as_object_mut)
            {
                raw.remove(name);
            }
        }
    }
    if priced && !delta.get("avg_price_source").is_some_and(|v| v == "trades") {
        result.remove("avg_price_source");
    }
    for (key, value) in delta {
        if let (Some(Value::Object(previous)), Value::Object(fields)) =
            (result.get_mut(&key), &value)
        {
            for (k, v) in fields {
                if !v.is_null() && (!trade || v != "") {
                    previous.insert(k.clone(), v.clone());
                }
            }
        } else if !value.is_null() && value != "" {
            result.insert(key, value);
        }
    }
    Ok((Value::Object(result).to_string(), incoming.1))
}

pub fn terminal(status: &str) -> bool {
    matches!(status, "已成交" | "已撤销" | "已拒绝" | "已过期")
}

#[derive(Default)]
pub struct Order {
    pub(crate) close: Option<i8>,
    pub(crate) submitted: bool,
    pub(crate) replaced: f64,
    pub(crate) reported: bool,
    pub(crate) fills: Vec<(FillKey, Shared<Trade>)>,
    pub(crate) revision: u64,
    pub fields: Fields,
    pub extra: Extra,
}

impl Order {
    pub fn merge(old: Option<&Self>, mut fields: Fields, mut extra: Extra) -> LedgerResult<Self> {
        if let Some(previous) = old {
            let changed = previous.fields.5 != fields.5;
            extra = merge_extra(&previous.extra, extra, changed, false, fields.6 > 0.)?;
            if !changed && fields.6 == 0. {
                fields.6 = previous.fields.6;
            }
        }
        Ok(Self {
            fields,
            extra,
            ..Default::default()
        })
    }

    pub fn update(&mut self, next: Self) {
        if self.fields.7.is_empty() {
            self.fields.7 = next.fields.7.clone();
        }
        let created = std::mem::take(&mut self.fields.7);
        self.fields = next.fields;
        self.fields.7 = created;
        self.extra = next.extra;
        self.revision += 1;
    }
    pub fn attach(&mut self, key: FillKey, t: Shared<Trade>) -> bool {
        for (k, old) in &mut self.fills {
            if old.same(&t) {
                return false;
            }
            let matches = if !key.3.trim().is_empty() && !k.3.trim().is_empty() {
                k.2 == key.2
                    && k.3.trim() == key.3.trim()
                    && (k.1 == key.1 || k.1.is_empty() || key.1.is_empty())
            } else {
                let a = old.read();
                let b = t.read();
                a.fields.1 == b.fields.1 && a.fields.2 == b.fields.2 && a.fields.3 == b.fields.3
            };
            if matches {
                if t.read().booked && !old.read().booked {
                    *old = t;
                    *k = key;
                    self.revision += 1;
                } else if old.read().booked && old.read().fields.3 == 0. {
                    let detail = t.read();
                    let mut booked = old.write();
                    if detail.fields.2 == booked.fields.2 && detail.fields.0 == booked.fields.0 {
                        booked.fields = detail.fields.clone();
                        booked.extra = detail.extra.clone();
                        *k = key;
                        self.revision += 1;
                    }
                }
                return false;
            }
        }
        self.fills.push((key, t));
        self.revision += 1;
        true
    }
    pub fn traded(&self) -> f64 {
        self.fills.iter().map(|(_, t)| t.read().fields.2).sum()
    }
    pub fn effective(&self) -> f64 {
        self.fields.5.max(self.traded())
    }
    pub fn evidence(&self, key: &Key) -> crate::execution::Evidence {
        (
            key.0.clone(),
            key.1.clone(),
            self.fields.0.clone(),
            self.fields.2,
            self.effective(),
            self.fields.4.clone(),
        )
    }
    pub fn remaining(&self) -> f64 {
        (self.fields.2 - self.effective()).max(0.)
    }
    pub fn same(&self, old: &Self) -> bool {
        self.fields == old.fields && self.extra == old.extra
    }
    pub fn terminal(&self) -> bool {
        terminal(&self.fields.4)
    }

    pub fn row(&self, key: &Key) -> OrderRow {
        (key.clone(), self.fields.clone(), self.extra.clone())
    }
}

pub struct Trade {
    pub(crate) booked: bool,
    pub(crate) delivered: bool,
    pub fields: Fill,
    pub extra: Extra,
    pub version: u64,
}

impl Trade {
    pub fn row(&self, key: &FillKey) -> TradeRow {
        (key.clone(), self.fields.clone(), self.extra.clone())
    }
}

#[derive(Default)]
pub struct Activity {
    pub orders: Recent<Key, Shared<Order>>,
    trades: Recent<FillKey, Shared<Trade>>,
    pub failures: Recent<String, Failure>,
    pub queries: HashMap<String, Query>,
    pub version: u64,
    pub started: String,
    pub dropped: bool,
}

impl Activity {
    pub fn fills_since(&self, order: &Key, since: u64) -> Vec<(FillKey, Shared<Trade>)> {
        self.trades
            .iter()
            .filter(|(k, t)| {
                t.read().version > since && k.0 == order.0 && t.read().fields.0 == order.1
            })
            .map(|(k, t)| (k.clone(), t.clone()))
            .collect()
    }
    pub fn reference(&self, key: &FillKey) -> Option<Shared<Trade>> {
        self.trades.get(key).cloned()
    }
    pub fn observe(&mut self, key: Key, order: Shared<Order>) {
        self.dropped |= self.orders.put(key, order, LIMIT);
    }

    pub fn trade(
        &mut self,
        (key, mut fields, mut extra): TradeRow,
        historical: bool,
        booked: Option<Shared<Trade>>,
    ) -> LedgerResult<()> {
        if key.3.is_empty() || fields.2 <= 0. {
            return Ok(());
        }
        let previous = self.trades.get(&key);
        if let Some(old) = previous {
            let old = old.read();
            if historical {
                return Ok(());
            }
            if fields.0.is_empty() {
                fields.0.clone_from(&old.fields.0);
            }
            if fields.1.is_empty() {
                fields.1.clone_from(&old.fields.1);
            }
            extra = merge_extra(&old.extra, extra, false, true, false)?;
            if old.version != 0 && old.fields == fields && old.extra == extra {
                return Ok(());
            }
        }
        self.version += 1;
        let version = if historical { 0 } else { self.version };
        let entity = booked.or_else(|| previous.cloned()).unwrap_or_else(|| {
            Shared::new(Trade {
                fields: fields.clone(),
                extra: extra.clone(),
                version,
                booked: false,
                delivered: false,
            })
        });
        {
            let mut t = entity.write();
            if t.booked && (t.fields.0 != fields.0 || t.fields.2 != fields.2) {
                return Ok(());
            }
            t.fields = fields;
            t.extra = extra;
            t.version = version;
        }
        self.dropped |= self.trades.put(key, entity, LIMIT);
        Ok(())
    }

    pub fn reconcile(&self, rows: Vec<TradeRow>, order: Key, since: u64) -> Vec<TradeRow> {
        let mut indexes = HashMap::new();
        let mut result = Vec::new();
        let mut insert = |row: TradeRow| {
            let i = *indexes.entry(row.0.clone()).or_insert(result.len());
            if i == result.len() {
                result.push(row);
            } else {
                result[i] = row;
            }
        };
        for row in rows {
            insert(row);
        }
        for (key, trade) in self.trades.iter() {
            let trade = trade.read();
            if trade.version > since
                && (indexes.contains_key(key) || (key.0 == order.0 && trade.fields.0 == order.1))
            {
                let row = trade.row(key);
                if let Some(&i) = indexes.get(key) {
                    result[i] = row;
                } else {
                    result.push(row);
                }
            }
        }
        result
    }

    pub fn symbols(&self) -> Vec<String> {
        let keys = self
            .orders
            .iter()
            .map(|(k, _)| &k.0)
            .chain(self.trades.iter().map(|(k, _)| &k.0));
        let mut symbols: Vec<_> = keys.cloned().collect::<HashSet<_>>().into_iter().collect();
        symbols.sort();
        symbols
    }

    pub fn records(&self, symbol: Option<&str>) -> Vec<TradeRow> {
        self.trades
            .iter()
            .filter(|(k, _)| symbol.is_none_or(|s| s == k.0))
            .map(|(k, t)| t.read().row(k))
            .collect()
    }
}

type AverageKey = (String, String, Option<String>, Option<String>);

fn average_key(symbol: &str, id: &str, attrs: &Attributes) -> AverageKey {
    let field = |k: &str| attrs.get(k).filter(|v| !v.is_null()).map(Value::to_string);
    (
        symbol.into(),
        id.into(),
        field("trading_day"),
        field("exchange_id"),
    )
}

impl Activity {
    pub fn enrich(&self, rows: &mut [OrderRow]) -> LedgerResult<()> {
        let mut pending = Vec::new();
        for (key, fields, extra) in rows {
            if !extra.0.contains("avg_price_source")
                && (fields.5 <= 0. || (fields.6 > 0. && fields.6.is_finite()))
            {
                continue;
            }
            let mut attrs = attributes(&extra.0)?;
            if attrs.get("avg_price_source").is_some_and(|v| v == "trades") {
                fields.6 = 0.;
                attrs.remove("avg_price_source");
                extra.0 = Value::Object(attrs.clone()).to_string();
            }
            if fields.5 > 0. && !(fields.6 > 0. && fields.6.is_finite()) {
                pending.push((average_key(&key.0, &key.1, &attrs), fields, extra, attrs));
            }
        }
        if pending.is_empty() {
            return Ok(());
        }
        let mut totals = HashMap::<AverageKey, (f64, f64)>::new();
        for (key, t) in self.trades.iter() {
            let t = t.read();
            let k = average_key(&key.0, &t.fields.0, &attributes(&t.extra.0)?);
            let entry = totals.entry(k).or_default();
            entry.0 += t.fields.2;
            if t.fields.3 <= 0. {
                entry.1 = f64::NAN;
            }
            entry.1 += t.fields.2 * t.fields.3;
        }
        for (k, fields, extra, mut attrs) in pending {
            if let Some(&(qty, amount)) = totals.get(&k) {
                if amount.is_finite() && (qty - fields.5).abs() <= 1e-9 * qty.max(fields.5).max(1.)
                {
                    fields.6 = amount / qty;
                    attrs.insert("avg_price_source".into(), "trades".into());
                    extra.0 = Value::Object(attrs).to_string();
                }
            }
        }
        Ok(())
    }
}
