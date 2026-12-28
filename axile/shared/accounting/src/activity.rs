//! 连接级历史。实时回报和历史视图共享可更新的实体，单独查询历史不参与记账。
use crate::resident::Key;
use crate::session::{Fields, Fill, FillKey};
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
// 柜台委托身份用于撤单与成交关联。
pub type NativeIdentity = HashMap<String, String>;
#[derive(Clone, Default, PartialEq)]
pub struct OrderInfo {
    pub account_id: Option<String>,
    pub exchange_time: Option<String>,
    pub conversion: Option<crate::assets::Conversion>,
    pub trading_day: String,
    pub exchange_id: String,
    pub offset: String,
    pub native_identity: Option<NativeIdentity>,
    // 可变的柜台展示字段不参与委托身份比较、撤单或改量核验。
    pub display_fields: BTreeMap<String, String>,
    pub avg_from_trades: bool,
    pub client_order_id: String,
    pub position_side: String,
    pub last_msg: String,
    pub native_symbol: String,
    pub exchange_order_id: String,
}

#[derive(Clone, Default, PartialEq)]
pub struct TradeInfo {
    pub weak_identity: bool,
    pub native_trade_id: Option<String>,
    pub account_id: Option<String>,
    pub conversion: Option<crate::assets::Conversion>,
    pub direction: String,
    pub offset: String,
    pub position_side: String,
    pub timestamp: Option<i64>,
    pub client_order_id: String,
    pub is_maker: Option<bool>,
    pub quote_asset: String,
    pub realized_pnl: Option<f64>,
    pub commission: Option<f64>,
    pub commission_asset: String,
    pub hedge_flag: String,
    pub order_sys_id: String,
    pub offset_flag: String,
    pub native_symbol: String,
    pub exchange_order_id: String,
}
pub type OrderRow = (Key, Fields, OrderInfo);
pub type TradeRow = (FillKey, Fill, TradeInfo);
pub type Failure = (
    String,
    String,
    String,
    String,
    Option<String>,
    String,
    String,
);

#[derive(Clone, Default)]
pub struct Query {
    pub scope: String,
    pub time: String,
    pub order_errors: Vec<String>,
    pub trade_errors: Vec<String>,
}

pub fn fill_id(key: &FillKey) -> &str {
    let id = key.3.trim();
    if key.1.is_empty() {
        id
    } else {
        crate::china_futures::trade_id(&key.2, id)
    }
}

/// 对账和回放按同一个键去重，展示保留柜台的原始补零。
pub fn normalize_fill((key, _, info): &mut TradeRow) {
    let id = fill_id(key);
    if id != key.3 {
        let original = key.3.trim();
        info.native_trade_id = (id != original).then(|| original.to_owned());
        key.3 = id.to_owned();
    }
}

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
pub const UNKNOWN_ORDER_TYPE: &str = "UNKNOWN";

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
    pub(crate) unit: Option<f64>,
    pub(crate) close: Option<i8>,
    pub(crate) close_today: Option<bool>,
    pub(crate) submitted: bool,
    pub(crate) replaced: f64,
    queried_creation: Option<String>,
    pub(crate) reported: bool,
    pub(crate) fills: Vec<(FillKey, Shared<Trade>)>,
    pub(crate) revision: u64,
    pub fields: Fields,
    pub info: OrderInfo,
}

impl Order {
    pub fn merge(old: Option<&Self>, mut fields: Fields, mut info: OrderInfo) -> Self {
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
            if let Some(prior) = &old.native_identity {
                let fields = info.native_identity.get_or_insert_with(Default::default);
                for (name, value) in prior {
                    if fields.get(name).is_none_or(String::is_empty) {
                        fields.insert(name.clone(), value.clone());
                    }
                }
            }
            if previous.fields.5 == fields.5 && fields.6 == 0. {
                fields.6 = previous.fields.6;
                info.avg_from_trades = old.avg_from_trades;
            }
        }
        Self {
            fields,
            info,
            ..Default::default()
        }
    }

    pub(crate) fn update(&mut self, next: Self) {
        let changed = !self.same(&next);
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

    pub fn row(&self, key: &Key) -> OrderRow {
        (key.clone(), self.fields.clone(), self.info.clone())
    }

    // 首次回报可能只含更新时间。仅对同一终态委托采用补查的更早创建时间，
    // 并只供当日委托展示，不改变实时状态、执行计时或归档。
    pub(crate) fn confirm_creation(&mut self, fields: &Fields, info: &OrderInfo) {
        let old = &self.fields;
        if self.queried_creation.is_some()
            || !self.terminal()
            || old.7 != old.8
            || fields.7 == old.7
            || fields.8 != old.8
            || fields.0 != old.0
            || fields.1 != old.1
            || fields.2 != old.2
            || fields.3 != old.3
            || fields.4 != old.4
            || fields.5 != old.5
            || info.account_id != self.info.account_id
            || info.trading_day != self.info.trading_day
            || info.exchange_id != self.info.exchange_id
            || info.client_order_id.trim().is_empty()
            || info.client_order_id != self.info.client_order_id
            || info.position_side != self.info.position_side
            || info.exchange_time != self.info.exchange_time
            || info.exchange_time.as_ref() != Some(&fields.8)
        {
            return;
        }
        if let (Ok(created), Ok(updated)) = (
            chrono::DateTime::parse_from_rfc3339(&fields.7),
            chrono::DateTime::parse_from_rfc3339(&fields.8),
        ) {
            if created.timestamp() > 0 && created < updated {
                self.queried_creation = Some(fields.7.clone());
            }
        }
    }

    pub(crate) fn activity_row(&self, key: &Key) -> OrderRow {
        let mut row = self.row(key);
        if let Some(created) = &self.queried_creation {
            row.1 .7.clone_from(created);
        }
        row
    }
}

pub(crate) fn valid_fill(fields: &Fill) -> bool {
    fields.2.is_finite() && fields.2 > 0. && fields.3.is_finite() && fields.3 > 0.
}

#[derive(Default)]
pub struct Trade {
    // 首次记账顺序只在账户会话内有效，活动明细后补不改变交付顺序。
    pub(crate) booked: Option<usize>,
    pub(crate) unit: Option<f64>,
    pub(crate) delivered: bool,
    pub fields: Fill,
    pub info: TradeInfo,
    pub version: u64,
}

impl Trade {
    pub(crate) fn from_row(row: &TradeRow) -> Self {
        Self {
            fields: row.1.clone(),
            info: row.2.clone(),
            ..Self::default()
        }
    }

    pub fn row(&self, key: &FillKey) -> TradeRow {
        (key.clone(), self.fields.clone(), self.info.clone())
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
        (key, mut fields, mut info): TradeRow,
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
            let old = old.read();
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
            info.is_maker = old.info.is_maker.or(info.is_maker);
            if !old.info.quote_asset.is_empty() {
                info.quote_asset.clone_from(&old.info.quote_asset);
            }
            info.realized_pnl = old.info.realized_pnl.or(info.realized_pnl);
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
                return false;
            }
        }
        self.version += 1;
        let version = if historical { 0 } else { self.version };
        let entity = booked.or_else(|| previous.cloned()).unwrap_or_default();
        {
            let mut t = entity.write();
            if t.booked.is_some() && (!historical || t.version == 0) {
                // 身份和数量由记账入口确定，活动记录仅补齐明细。
                info.native_trade_id.clone_from(&t.info.native_trade_id);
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
            .chain(self.trades.iter().map(|(k, _)| &k.0))
            .chain(
                self.failures
                    .iter()
                    .map(|(_, f)| &f.3)
                    .filter(|s| !s.is_empty()),
            );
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
    pub fn enrich(&self, rows: &mut [OrderRow], account: &crate::Account) {
        let mut pending = Vec::new();
        for (key, fields, info) in rows {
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
            return;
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
    }
}
