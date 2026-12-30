//! 连接级历史。实时回报和历史视图共享可更新的实体，单独查询历史不参与记账。
use crate::execution::same_fill;
use crate::order_state::{Conflict, OrderState, OrderView};
use crate::resident::Key;
use crate::session::{Fields, Fill, FillKey};
use chrono::{DateTime, FixedOffset};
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

#[derive(Clone, Default, PartialEq)]
pub(crate) struct Observation {
    pub direction: String,
    pub order_type: String,
    pub volume: f64,
    pub price: f64,
    pub state: OrderState,
    pub avg_price: f64,
    pub created: String,
    pub updated: String,
    pub info: OrderInfo,
}

impl Observation {
    pub fn from_fields(fields: Fields, info: OrderInfo) -> Result<Self, Conflict> {
        let (direction, order_type, volume, price, status, filled, avg_price, created, updated) =
            fields;
        if !volume.is_finite() || volume <= 0. || !filled.is_finite() || filled < 0. {
            return Err(Conflict::Terms);
        }
        let state = OrderState::observed(&status, filled)?;
        Ok(Self {
            direction,
            order_type,
            volume,
            price,
            state,
            avg_price,
            created,
            updated,
            info,
        })
    }

    pub fn exchange_time(&self) -> Option<DateTime<FixedOffset>> {
        DateTime::parse_from_rfc3339(self.info.exchange_time.as_deref()?)
            .ok()
            .filter(|t| t.timestamp() > 0)
    }
}

impl OrderInfo {
    // 快照可能省略身份字段，已绑定的身份不可由下一帧改写。
    fn complete_from(&mut self, old: &Self) -> Result<(), Conflict> {
        for (value, prior) in [
            (&mut self.trading_day, &old.trading_day),
            (&mut self.exchange_id, &old.exchange_id),
            (&mut self.client_order_id, &old.client_order_id),
            (&mut self.exchange_order_id, &old.exchange_order_id),
            (&mut self.position_side, &old.position_side),
            (&mut self.native_symbol, &old.native_symbol),
        ] {
            if value.is_empty() {
                value.clone_from(prior);
            } else if !prior.is_empty() && value != prior {
                return Err(Conflict::Identity);
            }
        }
        if self
            .account_id
            .as_ref()
            .zip(old.account_id.as_ref())
            .is_some_and(|(a, b)| a != b)
        {
            return Err(Conflict::Identity);
        }
        if self.account_id.is_none() {
            self.account_id.clone_from(&old.account_id);
        }
        if self.offset.is_empty() {
            self.offset.clone_from(&old.offset);
        }
        if old.conversion.is_some() {
            self.conversion.clone_from(&old.conversion);
        }
        if let Some(prior) = &old.native_identity {
            let fields = self.native_identity.get_or_insert_with(Default::default);
            for (name, value) in prior {
                if fields.get(name).is_none_or(String::is_empty) {
                    fields.insert(name.clone(), value.clone());
                }
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Terms {
    Same,
    Amended,
    KeepCurrent,
}

#[derive(Default)]
pub struct Order {
    pub(crate) unit: Option<f64>,
    pub(crate) close: Option<i8>,
    pub(crate) close_today: Option<bool>,
    pub(crate) submitted: bool,
    pub(crate) replaced: f64,
    queried_creation: Option<String>,
    pub(crate) fills: Vec<(FillKey, Shared<Trade>)>,
    pub(crate) revision: u64,
    pub(crate) observation: Observation,
}

impl Order {
    pub fn info(&self) -> &OrderInfo {
        &self.observation.info
    }

    pub(crate) fn observe(
        &mut self,
        mut next: Observation,
        terms: Terms,
    ) -> Result<bool, Conflict> {
        let old = &self.observation;
        let version = next
            .exchange_time()
            .zip(old.exchange_time())
            .map(|(a, b)| a.cmp(&b));
        let merged = old.state.merge(next.state, version)?;
        if !old.direction.is_empty() && old.direction != next.direction {
            return Err(Conflict::Terms);
        }
        let superseded = merged != next.state
            || (old.state == merged && version == Some(std::cmp::Ordering::Less));
        if superseded || terms == Terms::KeepCurrent {
            // 迟到的回执可能是唯一提供撤单身份的消息。旧查询仍可补充更高的累计量。
            let mut retained = old.clone();
            retained.info.complete_from(&next.info)?;
            if merged != old.state {
                retained.state = merged;
                retained.avg_price = next.avg_price;
                retained.info.avg_from_trades = next.info.avg_from_trades;
            }
            next = retained;
        } else {
            if terms == Terms::Same && old.volume > 0. && !same_fill(old.volume, next.volume) {
                return Err(Conflict::Terms);
            }
            next.info.complete_from(&old.info)?;
            if !old.created.is_empty() && old.state != OrderState::Unobserved {
                next.created.clone_from(&old.created);
            }
            if old.state.reported() == merged.reported() {
                self.merge_average(&mut next)?;
            }
            if old.state == merged && next.info.exchange_time.is_none() {
                next.info.exchange_time.clone_from(&old.info.exchange_time);
            }
        }
        if old == &next {
            return Ok(false);
        }
        merged.validate(next.volume, self.traded(), self.replaced)?;
        self.observation = next;
        self.revision += 1;
        Ok(true)
    }

    fn merge_average(&self, next: &mut Observation) -> Result<(), Conflict> {
        let old = &self.observation;
        if next.avg_price == 0. {
            next.avg_price = old.avg_price;
            next.info.avg_from_trades = old.info.avg_from_trades;
        } else if old.avg_price > 0. && !same_fill(old.avg_price, next.avg_price) {
            if same_fill(self.traded(), next.state.reported()) && next.state.reported() > 0. {
                // 完整逐笔的均价在读取时计算，不写回柜台观察。
                next.avg_price = old.avg_price;
                next.info.avg_from_trades = old.info.avg_from_trades;
            } else {
                match next.exchange_time().zip(old.exchange_time()) {
                    Some((a, b)) if a > b => {}
                    Some((a, b)) if a < b => next.avg_price = old.avg_price,
                    _ => return Err(Conflict::AveragePrice),
                }
            }
        }
        Ok(())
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
        if self.info().conversion.is_some() {
            row.2
                .conversion
                .clone_from(&self.observation.info.conversion);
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
    pub(crate) fn view(&self) -> OrderView {
        let o = &self.observation;
        let mut view = o.state.view(o.volume, self.traded());
        if self.submitted && o.state == OrderState::Unobserved {
            view.status = SUBMITTED;
        }
        view
    }

    pub fn effective(&self) -> f64 {
        self.view().effective
    }

    pub fn evidence(&self, key: &Key) -> crate::execution::Evidence {
        let o = &self.observation;
        let view = self.view();
        (
            key.0.clone(),
            key.1.clone(),
            o.direction.clone(),
            o.volume,
            view.effective,
            view.status.into(),
        )
    }

    pub fn remaining(&self) -> f64 {
        self.view().remaining
    }

    pub fn terminal(&self) -> bool {
        self.observation.state.terminal()
    }

    pub fn status(&self) -> &'static str {
        self.view().status
    }

    pub fn row(&self, key: &Key) -> OrderRow {
        let o = &self.observation;
        let view = self.view();
        let mut info = o.info.clone();
        let native = if info.avg_from_trades {
            0.
        } else {
            o.avg_price
        };
        let avg = average(self.priced_fills(), view.effective);
        info.avg_from_trades = avg.is_some();
        let fields = (
            o.direction.clone(),
            o.order_type.clone(),
            o.volume,
            o.price,
            view.status.into(),
            view.effective,
            avg.unwrap_or(native),
            o.created.clone(),
            o.updated.clone(),
        );
        (key.clone(), fields, info)
    }

    // 首次回报可能只含更新时间。仅对同一终态委托采用补查的更早创建时间，
    // 并只供当日委托展示，不改变实时状态、执行计时或归档。
    pub(crate) fn confirm_creation(&mut self, fields: &Fields, info: &OrderInfo) {
        let old = &self.observation;
        if self.queried_creation.is_some()
            || !self.terminal()
            || old.created != old.updated
            || fields.7 == old.created
            || fields.8 != old.updated
            || fields.0 != old.direction
            || fields.1 != old.order_type
            || fields.2 != old.volume
            || fields.3 != old.price
            || fields.4 != old.state.view(old.volume, 0.).status
            || fields.5 != old.state.reported()
            || info.account_id != old.info.account_id
            || info.trading_day != old.info.trading_day
            || info.exchange_id != old.info.exchange_id
            || info.client_order_id.trim().is_empty()
            || info.client_order_id != old.info.client_order_id
            || info.position_side != old.info.position_side
            || info.exchange_time != old.info.exchange_time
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
            // 实时单已从关联逐笔计算均价，历史窗口只补充没有关联逐笔的订单。
            if fields.5 > 0.
                && !(fields.6 > 0. && fields.6.is_finite())
                && !account
                    .orders
                    .get(key)
                    .is_some_and(|o| !o.read().fills.is_empty())
            {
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
