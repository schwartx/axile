//! 连接级历史。实时回报和历史视图共享不可变委托，单独查询历史不参与记账。
use crate::resident::{invalid, Key, LedgerResult};
use crate::session::{Fields, Fill, FillKey};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::hash::Hash;
use std::sync::Arc;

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

pub struct Order {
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
        Ok(Self { fields, extra })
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
    pub orders: Recent<Key, Arc<Order>>,
    trades: Recent<FillKey, Arc<Trade>>,
    pub failures: Recent<String, Failure>,
    pub queries: HashMap<String, Query>,
    pub version: u64,
    pub started: String,
    pub dropped: bool,
}

impl Activity {
    pub fn fills_since(&self, order: &Key, since: u64) -> Vec<(FillKey, Arc<Trade>)> {
        self.trades
            .iter()
            .filter(|(k, t)| t.version > since && k.0 == order.0 && t.fields.0 == order.1)
            .map(|(k, t)| (k.clone(), t.clone()))
            .collect()
    }
    pub fn reference(&self, key: &FillKey) -> Option<Arc<Trade>> {
        self.trades.get(key).cloned()
    }
    pub fn observe(&mut self, key: Key, order: Arc<Order>) {
        if let Some(old) = self.orders.get(&key) {
            if (old.terminal() && !order.terminal()) || old.fields.5 > order.fields.5 {
                return;
            }
        }
        self.dropped |= self.orders.put(key, order, LIMIT);
    }

    pub fn trade(
        &mut self,
        (key, mut fields, mut extra): TradeRow,
        historical: bool,
    ) -> LedgerResult<()> {
        if key.3.is_empty() || fields.2 <= 0. {
            return Ok(());
        }
        if let Some(old) = self.trades.get(&key) {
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
        self.dropped |= self.trades.put(
            key,
            Arc::new(Trade {
                fields,
                extra,
                version,
            }),
            LIMIT,
        );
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
            .map(|(k, t)| t.row(k))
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
