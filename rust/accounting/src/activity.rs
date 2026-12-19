//! 连接级历史。实时回报和历史视图共享可更新的实体，单独查询历史不参与记账。
use crate::resident::{Key, LedgerResult};
use crate::session::{Fields, Fill, FillKey};
use crate::RawPayload;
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
    pub(crate) fn write(&self) -> RwLockWriteGuard<'_, T> {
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
// 原始展示载荷与换算证据只透传。定位、开平及均价来源独立于载荷。
pub type CtpKey = (i32, i32, String, String, String);
#[derive(Clone, Default, PartialEq)]
pub struct OrderInfo {
    pub account_id: Option<String>,
    pub exchange_time: Option<String>,
    pub conversion: Option<crate::assets::Conversion>,
    pub trading_day: String,
    pub exchange_id: String,
    pub offset: String,
    pub ctp_key: Option<CtpKey>,
    pub avg_from_trades: bool,
    pub client_order_id: String,
    pub position_side: String,
    pub last_msg: String,
    pub native_symbol: String,
    pub exchange_order_id: String,
}

#[derive(Clone, Default, PartialEq)]
pub struct TradeInfo {
    pub account_id: Option<String>,
    pub conversion: Option<crate::assets::Conversion>,
    pub direction: String,
    pub offset: String,
    pub position_side: String,
    pub timestamp: Option<i64>,
    pub client_order_id: String,
    pub commission: Option<f64>,
    pub commission_asset: String,
    pub hedge_flag: String,
    pub order_sys_id: String,
    pub offset_flag: String,
    pub native_symbol: String,
    pub exchange_order_id: String,
}
pub type OrderRow = (Key, Fields, OrderInfo, RawPayload);
pub type TradeRow = (FillKey, Fill, TradeInfo, RawPayload);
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

    pub(crate) fn remove(&mut self, key: &K) -> Option<V> {
        let (seq, value) = self.rows.remove(key)?;
        self.keys.remove(&seq);
        Some(value)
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

pub const BUY: &str = "BUY";
pub const SELL: &str = "SELL";
pub const LIMIT_ORDER: &str = "LIMIT";
pub const MARKET_ORDER: &str = "MARKET";

pub const PENDING: &str = "待成交";
pub const SUBMITTED: &str = "已报";
pub const PARTIALLY_FILLED: &str = "部分成交";
pub const UNKNOWN: &str = "状态未知";
pub const FILLED: &str = "已成交";
pub const CANCELED: &str = "已撤销";
pub const REJECTED: &str = "已拒绝";
pub const EXPIRED: &str = "已过期";

pub const ACTIVE_STATUSES: &[&str] = &[PENDING, SUBMITTED, PARTIALLY_FILLED];
pub const TERMINAL_STATUSES: &[&str] = &[FILLED, CANCELED, REJECTED, EXPIRED];

pub fn active(status: &str) -> bool {
    ACTIVE_STATUSES.contains(&status)
}

pub fn terminal(status: &str) -> bool {
    TERMINAL_STATUSES.contains(&status)
}

pub(crate) struct FillState {
    pub traded: f64,
    pub effective: f64,
    pub remaining: f64,
    pub aligned: bool,
}

#[derive(Default)]
pub struct Order {
    pub(crate) close: Option<i8>,
    pub(crate) close_today: Option<bool>,
    pub(crate) submitted: bool,
    pub(crate) replaced: f64,
    pub(crate) reported: bool,
    pub(crate) fills: Vec<(FillKey, Shared<Trade>)>,
    pub(crate) revision: u64,
    pub fields: Fields,
    pub info: OrderInfo,
    pub(crate) raw: RawPayload,
}

impl Order {
    pub fn merge(
        old: Option<&Self>,
        mut fields: Fields,
        mut info: OrderInfo,
        raw: RawPayload,
    ) -> Self {
        if let Some(previous) = old.filter(|o| !o.fields.4.is_empty()) {
            let old = &previous.info;
            if old.conversion.is_some() {
                info.conversion.clone_from(&old.conversion);
            }
            for (value, prior) in [
                (&mut info.trading_day, &old.trading_day),
                (&mut info.exchange_id, &old.exchange_id),
                (&mut info.offset, &old.offset),
                (&mut info.client_order_id, &old.client_order_id),
                (&mut info.position_side, &old.position_side),
                (&mut info.native_symbol, &old.native_symbol),
                (&mut info.exchange_order_id, &old.exchange_order_id),
            ] {
                if value.is_empty() {
                    value.clone_from(prior);
                }
            }
            if info.account_id.is_none() {
                info.account_id.clone_from(&old.account_id);
            }
            if info.exchange_time.is_none()
                && previous.fields.4 == fields.4
                && previous.fields.5 == fields.5
            {
                info.exchange_time.clone_from(&old.exchange_time);
            }
            match (&mut info.ctp_key, &old.ctp_key) {
                (slot @ None, Some(_)) => slot.clone_from(&old.ctp_key),
                (Some(next), Some(old)) => {
                    if next.3.is_empty() {
                        next.3.clone_from(&old.3);
                    }
                    if next.4.is_empty() {
                        next.4.clone_from(&old.4);
                    }
                }
                _ => {}
            }
            if previous.fields.5 == fields.5 && fields.6 == 0. {
                fields.6 = previous.fields.6;
                info.avg_from_trades = old.avg_from_trades;
            }
        }
        Self {
            fields,
            info,
            raw,
            ..Default::default()
        }
    }

    pub(crate) fn update(&mut self, next: Self) {
        let changed = !self.same(&next);
        self.raw.refresh(next.raw);
        if !changed {
            return;
        }
        if self.fields.7.is_empty() {
            self.fields.7 = next.fields.7.clone();
        }
        let created = std::mem::take(&mut self.fields.7);
        self.fields = next.fields;
        self.fields.7 = created;
        self.info = next.info;
        self.revision += 1;
    }
    // 实盘成交已经由 Account 按交易所身份去重，重复快照只会带回同一实体。
    pub(crate) fn attach(&mut self, key: FillKey, trade: Shared<Trade>) {
        if !self.fills.iter().any(|(_, old)| old.same(&trade)) {
            self.fills.push((key, trade));
            self.revision += 1;
        }
    }
    pub(crate) fn fill_row(&self, key: &FillKey, trade: &Trade) -> TradeRow {
        let mut row = trade.row(key);
        if self.info.conversion.is_some() {
            row.2.conversion.clone_from(&self.info.conversion);
        }
        row
    }
    pub(crate) fn trades(&self) -> Vec<TradeRow> {
        self.fills
            .iter()
            .map(|(id, trade)| self.fill_row(id, &trade.read()))
            .collect()
    }

    pub fn traded(&self) -> f64 {
        self.fills.iter().map(|(_, t)| t.read().fields.2).sum()
    }
    pub(crate) fn priced_fills(&self) -> (f64, f64) {
        self.fills
            .iter()
            .fold((0., 0.), |(qty, amount), (_, trade)| {
                let t = trade.read();
                if valid_fill(&t.fields) {
                    (qty + t.fields.2, amount + t.fields.2 * t.fields.3)
                } else {
                    (qty, amount)
                }
            })
    }
    pub(crate) fn fill_state(&self) -> FillState {
        let traded = self.traded();
        let effective = crate::execution::filled_quantity(self.fields.2, self.fields.5, traded);
        FillState {
            traded,
            effective,
            remaining: (self.fields.2 - effective).max(0.),
            aligned: self.reported && crate::execution::same_fill(self.fields.5, traded),
        }
    }
    pub fn effective(&self) -> f64 {
        self.fill_state().effective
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
        self.fill_state().remaining
    }
    pub fn same(&self, old: &Self) -> bool {
        self.fields == old.fields && self.info == old.info
    }
    pub fn terminal(&self) -> bool {
        terminal(&self.fields.4)
    }

    pub(crate) fn terminal_row(&self, key: &Key, filled: f64) -> OrderRow {
        let mut row = self.row(key);
        if filled > row.1 .5 {
            row.1 .5 = filled;
            row.1 .6 = average(self.priced_fills(), filled).unwrap_or_default();
            row.2.avg_from_trades = row.1 .6 > 0.;
        }
        row
    }

    pub fn row(&self, key: &Key) -> OrderRow {
        (
            key.clone(),
            self.fields.clone(),
            self.info.clone(),
            self.raw.clone(),
        )
    }
}

pub(crate) fn valid_fill(fields: &Fill) -> bool {
    fields.2.is_finite() && fields.2 > 0. && fields.3.is_finite() && fields.3 > 0.
}

pub struct Trade {
    // 首次记账顺序只在账户会话内有效，活动明细后补不改变交付顺序。
    pub(crate) booked: Option<usize>,
    pub(crate) delivered: bool,
    pub fields: Fill,
    pub info: TradeInfo,
    pub(crate) raw: RawPayload,
    pub version: u64,
}

impl Trade {
    pub(crate) fn from_row(row: &TradeRow) -> Self {
        Self {
            fields: row.1.clone(),
            info: row.2.clone(),
            raw: row.3.clone(),
            version: 0,
            booked: None,
            delivered: false,
        }
    }

    pub fn row(&self, key: &FillKey) -> TradeRow {
        (
            key.clone(),
            self.fields.clone(),
            self.info.clone(),
            self.raw.clone(),
        )
    }
}

#[derive(Default)]
pub struct Activity {
    pub orders: Recent<Key, Shared<Order>>,
    pub(crate) trades: Recent<FillKey, Shared<Trade>>,
    pub failures: Recent<String, Failure>,
    pub queries: HashMap<String, Query>,
    pub version: u64,
    pub started: String,
    pub dropped: bool,
}

impl Activity {
    pub fn observe(&mut self, key: Key, order: Shared<Order>) {
        self.dropped |= self.orders.put(key, order, LIMIT);
    }

    pub fn trade(
        &mut self,
        (key, mut fields, mut info, raw): TradeRow,
        historical: bool,
        booked: Option<Shared<Trade>>,
    ) -> bool {
        if key.3.is_empty() || fields.2 <= 0. {
            return false;
        }
        if let Some(t) = &booked {
            let t = t.read();
            if t.booked.is_none() || !t.agrees(&fields, &info) {
                return false;
            }
        }
        let previous = self.trades.get(&key);
        if let Some(old) = previous {
            let mut old = old.write();
            if historical {
                return false;
            }
            if fields.0.is_empty() {
                fields.0.clone_from(&old.fields.0);
            }
            if fields.1.is_empty() {
                fields.1.clone_from(&old.fields.1);
            }
            if old.info.conversion.is_some() {
                info.conversion.clone_from(&old.info.conversion);
            }
            info.timestamp = info.timestamp.or(old.info.timestamp);
            if info.commission.is_none() {
                info.commission = old.info.commission;
                info.commission_asset.clone_from(&old.info.commission_asset);
            }
            for (value, prior) in [
                (&mut info.direction, &old.info.direction),
                (&mut info.offset, &old.info.offset),
                (&mut info.position_side, &old.info.position_side),
                (&mut info.client_order_id, &old.info.client_order_id),
                (&mut info.hedge_flag, &old.info.hedge_flag),
                (&mut info.order_sys_id, &old.info.order_sys_id),
                (&mut info.offset_flag, &old.info.offset_flag),
                (&mut info.native_symbol, &old.info.native_symbol),
                (&mut info.exchange_order_id, &old.info.exchange_order_id),
            ] {
                if value.is_empty() {
                    value.clone_from(prior);
                }
            }
            if old.version != 0
                && old.fields == fields
                && old.info == info
                && booked
                    .as_ref()
                    .is_none_or(|t| previous.is_some_and(|p| p.same(t)))
            {
                old.raw.refresh(raw);
                return false;
            }
        }
        self.version += 1;
        let version = if historical { 0 } else { self.version };
        let entity = booked.or_else(|| previous.cloned()).unwrap_or_else(|| {
            Shared::new(Trade {
                fields: fields.clone(),
                info: info.clone(),
                raw: RawPayload::default(),
                version,
                booked: None,
                delivered: false,
            })
        });
        {
            let mut t = entity.write();
            if t.booked.is_some() && (!historical || t.version == 0) {
                // 身份和数量由记账入口确定，活动记录仅补齐明细。
                t.fields.1 = fields.1;
                if t.fields.3 == 0. {
                    t.fields.3 = fields.3;
                }
                t.fields.4 = fields.4;
            } else if t.booked.is_none() {
                t.fields = fields;
            }
            if !historical || t.version == 0 {
                t.info = info;
                t.raw.refresh(raw);
                t.version = version;
            }
        }
        self.dropped |= self.trades.put(key, entity, LIMIT);
        true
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

pub(crate) fn average((qty, amount): (f64, f64), reported: f64) -> Option<f64> {
    (qty > 0. && amount.is_finite() && crate::execution::same_fill(qty, reported))
        .then(|| amount / qty)
}

type AverageKey = (String, String, String, String);

impl Activity {
    pub fn enrich(&self, rows: &mut [OrderRow], account: &crate::Account) -> LedgerResult<()> {
        let mut pending = Vec::new();
        for (key, fields, info, _) in rows {
            if info.avg_from_trades {
                fields.6 = 0.;
                info.avg_from_trades = false;
            }
            if fields.5 > 0. && !(fields.6 > 0. && fields.6.is_finite()) {
                // 实时单直接读所关联的全部逐笔，历史窗口淘汰不可改变成交均价。
                if let Some(entity) = account.orders.get(key) {
                    let order = entity.read();
                    if !order.fills.is_empty() {
                        if let Some(avg) = average(order.priced_fills(), fields.5) {
                            fields.6 = avg;
                            info.avg_from_trades = true;
                        }
                        continue;
                    }
                }
                pending.push((
                    (
                        key.0.clone(),
                        key.1.clone(),
                        info.trading_day.clone(),
                        info.exchange_id.clone(),
                    ),
                    fields,
                    info,
                ));
            }
        }
        if pending.is_empty() {
            return Ok(());
        }
        let mut totals = HashMap::<AverageKey, (f64, f64)>::new();
        for (key, t) in self.trades.iter() {
            let t = t.read();
            let k = (
                key.0.clone(),
                t.fields.0.clone(),
                key.1.clone(),
                key.2.clone(),
            );
            let entry = totals.entry(k).or_default();
            entry.0 += t.fields.2;
            if t.fields.3 <= 0. {
                entry.1 = f64::NAN;
            }
            entry.1 += t.fields.2 * t.fields.3;
        }
        for (k, fields, info) in pending {
            if let Some(avg) = totals.get(&k).and_then(|total| average(*total, fields.5)) {
                fields.6 = avg;
                info.avg_from_trades = true;
            }
        }
        Ok(())
    }
}
