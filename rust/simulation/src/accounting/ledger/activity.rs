//! 连接级历史。实时回报和历史视图共享不可变委托，单独查询历史不参与记账。
use super::{Fields, Fill, FillKey, Key};
use pyo3::{prelude::*, types::PyDict};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::hash::Hash;
use std::sync::Arc;

pub(super) const LIMIT: usize = 2000;
pub(super) type Extra = (Py<PyDict>, Py<PyAny>);
pub(super) type OrderRow = (Key, Fields, Extra);
pub(super) type TradeRow = (FillKey, Fill, Extra);
pub(super) type Failure = (
    String,
    String,
    String,
    String,
    Option<String>,
    String,
    String,
);
pub(super) type Query = (String, Vec<String>, String);

pub(super) struct Recent<K, V> {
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

fn copy_extra(py: Python<'_>, extra: &Extra) -> Extra {
    (extra.0.clone_ref(py), extra.1.clone_ref(py))
}

fn equal(py: Python<'_>, a: &Extra, b: &Extra) -> PyResult<bool> {
    Ok(a.0.bind(py).eq(b.0.bind(py))? && a.1.bind(py).eq(b.1.bind(py))?)
}

fn clear(dict: &Bound<'_, PyDict>, key: &str) -> PyResult<()> {
    if dict.contains(key)? {
        dict.del_item(key)?;
    }
    Ok(())
}

fn merge_extra(
    py: Python<'_>,
    old: &Extra,
    incoming: Extra,
    volume_changed: bool,
    trade: bool,
) -> PyResult<Extra> {
    let result = old.0.bind(py).copy()?;
    if volume_changed {
        clear(&result, "avg_price_source")?;
        for name in ["filled_amount", "cum_quote"] {
            clear(&result, name)?;
        }
        if let Some(raw) = result.get_item("raw_order_data")? {
            if let Ok(raw) = raw.cast::<PyDict>() {
                let raw = raw.copy()?;
                clear(&raw, "filled_amount")?;
                clear(&raw, "cum_quote")?;
                result.set_item("raw_order_data", raw)?;
            }
        }
    }
    for (key, value) in incoming.0.bind(py).iter() {
        if let (Some(previous), Ok(delta)) = (result.get_item(&key)?, value.cast::<PyDict>()) {
            if let Ok(previous) = previous.cast::<PyDict>() {
                let nested = previous.copy()?;
                for (k, v) in delta.iter() {
                    if !v.is_none() && (!trade || !v.eq("")?) {
                        nested.set_item(k, v)?;
                    }
                }
                result.set_item(key, nested)?;
                continue;
            }
        }
        if !value.is_none() && !value.eq("")? {
            result.set_item(key, value)?;
        }
    }
    Ok((result.unbind(), incoming.1))
}

pub(super) struct Order {
    pub fields: Fields,
    pub extra: Extra,
}

impl Order {
    pub fn merge(
        py: Python<'_>,
        old: Option<&Self>,
        mut fields: Fields,
        mut extra: Extra,
    ) -> PyResult<Self> {
        if let Some(previous) = old {
            let changed = previous.fields.5 != fields.5;
            let from_trades = extra
                .0
                .bind(py)
                .get_item("avg_price_source")?
                .map(|v| v.eq("trades"))
                .transpose()?
                .unwrap_or(false);
            extra = merge_extra(py, &previous.extra, extra, changed, false)?;
            if fields.6 > 0. && !from_trades {
                clear(extra.0.bind(py), "avg_price_source")?;
            }
            if !changed && fields.6 == 0. {
                fields.6 = previous.fields.6;
            }
        }
        Ok(Self { fields, extra })
    }

    pub fn same(&self, py: Python<'_>, old: &Self) -> PyResult<bool> {
        Ok(self.fields == old.fields && equal(py, &self.extra, &old.extra)?)
    }

    pub fn terminal(&self) -> bool {
        matches!(
            self.fields.4.as_str(),
            "已成交" | "已撤销" | "已拒绝" | "已过期"
        )
    }

    pub fn row(&self, py: Python<'_>, key: &Key) -> OrderRow {
        (
            key.clone(),
            self.fields.clone(),
            copy_extra(py, &self.extra),
        )
    }
}

struct Trade {
    fields: Fill,
    extra: Extra,
    version: u64,
}

impl Trade {
    fn row(&self, py: Python<'_>, key: &FillKey) -> TradeRow {
        (
            key.clone(),
            self.fields.clone(),
            copy_extra(py, &self.extra),
        )
    }
}

#[derive(Default)]
pub(super) struct Activity {
    pub orders: Recent<Key, Arc<Order>>,
    trades: Recent<FillKey, Trade>,
    pub failures: Recent<String, Failure>,
    pub queries: HashMap<String, Query>,
    pub version: u64,
    pub started: String,
    pub dropped: bool,
}

impl Activity {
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
        py: Python<'_>,
        (key, mut fields, mut extra): TradeRow,
        historical: bool,
    ) -> PyResult<()> {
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
            extra = merge_extra(py, &old.extra, extra, false, true)?;
            if old.version != 0 && old.fields == fields && equal(py, &old.extra, &extra)? {
                return Ok(());
            }
        }
        self.version += 1;
        let version = if historical { 0 } else { self.version };
        self.dropped |= self.trades.put(
            key,
            Trade {
                fields,
                extra,
                version,
            },
            LIMIT,
        );
        Ok(())
    }

    pub fn reconcile(
        &self,
        py: Python<'_>,
        rows: Vec<TradeRow>,
        order: Key,
        since: u64,
    ) -> Vec<TradeRow> {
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
                let row = trade.row(py, key);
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

    pub fn records(&self, py: Python<'_>, symbol: Option<&str>) -> Vec<TradeRow> {
        self.trades
            .iter()
            .filter(|(k, _)| symbol.is_none_or(|s| s == k.0))
            .map(|(k, t)| t.row(py, k))
            .collect()
    }
}

type AverageKey = (String, String, Option<String>, Option<String>);

fn average_key(py: Python<'_>, symbol: &str, id: &str, extra: &Extra) -> PyResult<AverageKey> {
    let field = |name: &str| -> PyResult<Option<String>> {
        extra
            .0
            .bind(py)
            .get_item(name)?
            .filter(|v| !v.is_none())
            .map(|v| v.str()?.extract::<String>())
            .transpose()
    };
    Ok((
        symbol.into(),
        id.into(),
        field("trading_day")?,
        field("exchange_id")?,
    ))
}

impl Activity {
    // 仅投影展示均价，不把逐笔推算值回写到柜台回报。
    pub fn enrich(&self, py: Python<'_>, rows: &mut [OrderRow]) -> PyResult<()> {
        let mut pending = Vec::new();
        for (key, fields, extra) in rows {
            let derived = extra
                .0
                .bind(py)
                .get_item("avg_price_source")?
                .map(|v| v.eq("trades"))
                .transpose()?
                .unwrap_or(false);
            if derived {
                fields.6 = 0.;
                let copy = extra.0.bind(py).copy()?;
                clear(&copy, "avg_price_source")?;
                extra.0 = copy.unbind();
            }
            if fields.5 > 0. && !(fields.6 > 0. && fields.6.is_finite()) {
                pending.push((average_key(py, &key.0, &key.1, extra)?, fields, extra));
            }
        }
        if pending.is_empty() {
            return Ok(());
        }
        let mut totals = HashMap::<AverageKey, (f64, f64)>::new();
        for (key, t) in self.trades.iter() {
            let k = average_key(py, &key.0, &t.fields.0, &t.extra)?;
            let entry = totals.entry(k).or_default();
            entry.0 += t.fields.2;
            if t.fields.3 <= 0. {
                entry.1 = f64::NAN;
            }
            entry.1 += t.fields.2 * t.fields.3;
        }
        for (k, fields, extra) in pending {
            if let Some(&(qty, amount)) = totals.get(&k) {
                if amount.is_finite() && (qty - fields.5).abs() <= 1e-9 * qty.max(fields.5).max(1.)
                {
                    fields.6 = amount / qty;
                    let copy = extra.0.bind(py).copy()?;
                    copy.set_item("avg_price_source", "trades")?;
                    extra.0 = copy.unbind();
                }
            }
        }
        Ok(())
    }
}
