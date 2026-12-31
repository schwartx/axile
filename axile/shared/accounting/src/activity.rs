//! 连接级历史。实时回报和历史视图共享可更新的实体，单独查询历史不参与记账。
use crate::execution::same_fill;
use crate::order_state::{Conflict, FinishReason, OrderState, OrderView};
use crate::resident::Key;
use crate::session::{Fill, FillKey};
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
    pub direction: String,
    pub order_type: String,
    pub volume: f64,
    pub price: f64,
    pub avg_price: f64,
    pub created: String,
    pub updated: String,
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
/// 柜台输入或对外快照。账本内部只保存 OrderState。
#[derive(Clone, PartialEq)]
pub struct OrderRow {
    pub key: Key,
    pub info: OrderInfo,
    pub status: String,
    pub filled: f64,
}

impl OrderRow {
    pub fn remaining(&self) -> f64 {
        (self.info.volume - self.filled).max(0.)
    }

    pub fn filled_ratio(&self) -> f64 {
        if self.info.volume > 0. {
            self.filled / self.info.volume
        } else {
            0.
        }
    }

    pub(crate) fn state(&self) -> Result<OrderState, Conflict> {
        OrderState::observed(&self.status, self.filled, self.info.volume)
    }
}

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

pub(crate) enum OrderOffset {
    Unspecified,
    Open,
    Close { today: Option<bool> },
    Unknown,
}

impl OrderInfo {
    // 柜台回报用 CLOSETODAY，部分接口沿用报单时的 close_today。
    // 未提供开平的现货委托和无法识别的开平标记必须分开处理。
    pub(crate) fn order_offset(&self) -> OrderOffset {
        let offset = self.offset.as_str();
        if offset.is_empty() || offset.eq_ignore_ascii_case("NONE") {
            OrderOffset::Unspecified
        } else if offset.eq_ignore_ascii_case("OPEN") {
            OrderOffset::Open
        } else if offset.eq_ignore_ascii_case("CLOSE") {
            OrderOffset::Close { today: None }
        } else if offset.eq_ignore_ascii_case("CLOSETODAY")
            || offset.eq_ignore_ascii_case("CLOSE_TODAY")
        {
            OrderOffset::Close { today: Some(true) }
        } else if offset.eq_ignore_ascii_case("CLOSEYESTERDAY")
            || offset.eq_ignore_ascii_case("CLOSE_YESTERDAY")
        {
            OrderOffset::Close { today: Some(false) }
        } else {
            OrderOffset::Unknown
        }
    }

    pub(crate) fn exchange_time(&self) -> Option<DateTime<FixedOffset>> {
        DateTime::parse_from_rfc3339(self.exchange_time.as_deref()?)
            .ok()
            .filter(|t| t.timestamp() > 0)
    }

    pub(crate) fn same_client_order(&self, other: &Self) -> bool {
        !self.client_order_id.trim().is_empty()
            && self.client_order_id == other.client_order_id
            && self.account_id == other.account_id
            && self.trading_day == other.trading_day
            && self.exchange_id == other.exchange_id
            && self.position_side == other.position_side
            && self.direction == other.direction
            && self.order_type == other.order_type
    }

    // 快照可能省略身份字段，已绑定的身份不可由下一帧改写。
    fn complete_identity(&mut self, old: &Self) -> Result<(), Conflict> {
        for (value, prior) in [
            (&mut self.direction, &old.direction),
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
        match (&self.account_id, &old.account_id) {
            (Some(a), Some(b)) if a != b => return Err(Conflict::Identity),
            (None, Some(_)) => self.account_id.clone_from(&old.account_id),
            _ => {}
        }
        if self.offset.is_empty() {
            self.offset.clone_from(&old.offset);
        }
        if self.conversion.is_none() {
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
pub(crate) enum Update {
    Report,
    Query {
        stale: bool,
    },
    Submission {
        close: Option<i8>,
        today: Option<bool>,
    },
}

#[derive(PartialEq, Eq)]
pub(crate) enum Change {
    Unchanged,
    Display,
    Facts,
}

#[derive(Default)]
pub struct Order {
    pub(crate) unit: Option<f64>,
    pub(crate) close: Option<i8>,
    pub(crate) close_today: Option<bool>,
    pub(crate) submitted: bool,
    pub(crate) replaced: f64,
    average_disputed: bool,
    // 只在收到柜台时间的那一帧核实来源，后续本地展示时间不参与判断。
    verified_update: bool,
    queried_creation: Option<String>,
    pub(crate) fills: Vec<(FillKey, Shared<Trade>)>,
    pub info: OrderInfo,
    pub(crate) state: OrderState,
}

impl Order {
    // 合并回报前先核实原始身份，避免沿用旧值后误认同一笔改单。只比较柜台提供的更新时间。
    fn amendment_time(&self, info: &OrderInfo) -> Option<DateTime<FixedOffset>> {
        let prior = &self.info;
        if self.state == OrderState::Unobserved
            || prior.order_type != LIMIT_ORDER
            || !info.same_client_order(prior)
            || info.exchange_order_id != prior.exchange_order_id
            || info.offset != prior.offset
            || info.native_symbol != prior.native_symbol
            || info.native_identity != prior.native_identity
            || info.exchange_time.as_ref() != Some(&info.updated)
            || !self.verified_update
        {
            return None;
        }
        let before = prior.exchange_time()?;
        let after = info.exchange_time()?;
        (after > before).then_some(after)
    }

    fn merge_terms(
        &self,
        next: &OrderInfo,
        state: OrderState,
        info: &mut OrderInfo,
    ) -> Result<Option<DateTime<FixedOffset>>, Conflict> {
        // 预登记只占用数量，柜台也可能暂时未给出委托类型。
        if info.order_type.is_empty() || info.order_type == UNKNOWN_ORDER_TYPE {
            info.order_type.clone_from(&next.order_type);
            info.price = next.price;
        } else if next.order_type != UNKNOWN_ORDER_TYPE && info.order_type != next.order_type {
            return Err(Conflict::Terms);
        }
        if info.volume == 0. {
            info.volume = next.volume;
        }
        let resized = !same_fill(info.volume, next.volume);
        let repriced = info.order_type == LIMIT_ORDER
            && next.order_type == LIMIT_ORDER
            && !same_fill(info.price, next.price);
        if !resized && !repriced {
            return Ok(None);
        }
        let amendable = match state {
            OrderState::Working(q) => q < next.volume,
            OrderState::Finished(FinishReason::Rejected, _) | OrderState::Unobserved => false,
            OrderState::Finished(..) => true,
        };
        if self.terminal()
            || self.replaced != 0.
            || !next.price.is_finite()
            || next.price <= 0.
            || !amendable
        {
            return Err(Conflict::Terms);
        }
        let updated = self.amendment_time(next).ok_or(Conflict::Terms)?;
        info.volume = next.volume;
        info.price = next.price;
        Ok(Some(updated))
    }

    pub(crate) fn observe(
        &mut self,
        next: OrderInfo,
        incoming: OrderState,
        update: Update,
        allow_amendment: impl FnOnce(&Order, &OrderInfo, DateTime<FixedOffset>) -> bool,
    ) -> Result<Change, Conflict> {
        use std::cmp::Ordering::{Equal, Greater, Less};
        let old = &self.info;
        let submitted = matches!(update, Update::Submission { .. });
        let (close, today) = match update {
            Update::Submission {
                close: Some(side),
                today,
            } => (Some(side), today),
            _ => match next.order_offset() {
                OrderOffset::Close { today } => {
                    (Some(crate::resident::sign(next.direction == SELL)), today)
                }
                _ => (None, None),
            },
        };
        if self.close.zip(close).is_some_and(|(a, b)| a != b)
            || self.close_today.zip(today).is_some_and(|(a, b)| a != b)
        {
            return Err(Conflict::Terms);
        }
        let mut info = old.clone();
        info.complete_identity(&next)?;
        let version = next
            .exchange_time()
            .zip(old.exchange_time())
            .map(|(a, b)| a.cmp(&b));
        let stale = matches!(update, Update::Query { stale: true });
        let state = self.state.merge(incoming, version, stale)?;
        let fresh = !stale && version != Some(Less);
        let current = fresh && incoming == state;
        let amendment = if current || submitted || old.volume == 0. {
            self.merge_terms(&next, incoming, &mut info)?
        } else {
            None
        };
        state.validate(info.volume, self.traded(), self.replaced)?;
        // 身份、版本、累计量都已核实，执行层才可以记录改量证据。
        if let Some(at) = amendment {
            if submitted || !allow_amendment(self, &next, at) {
                return Err(Conflict::Terms);
            }
        }
        // 均价只对应一个累计量。旧查询补量时，原均价随之失效。
        let advanced = state.reported() > self.state.reported();
        let mut disputed = self.average_disputed && !advanced;
        if advanced {
            info.avg_price = 0.;
            info.avg_from_trades = false;
        }
        if fresh && incoming.reported() == state.reported() && next.avg_price > 0. {
            // 无法排序的均价不参与估值，逐笔齐全后由 row 计算真实均价。
            disputed = version != Some(Greater)
                && (disputed
                    || (info.avg_price > 0. && !same_fill(info.avg_price, next.avg_price)));
            info.avg_price = if disputed { 0. } else { next.avg_price };
            info.avg_from_trades = !disputed && next.avg_from_trades;
        }
        let verified_update = if current && next.exchange_time.is_some() {
            info.exchange_time = next.exchange_time;
            info.exchange_time.as_ref() == Some(&next.updated)
                || (version == Some(Equal) && self.verified_update)
        } else {
            self.verified_update
        };
        let facts = self.state != state
            || old != &info
            || (submitted && !self.submitted)
            || self.verified_update != verified_update;
        if current {
            if old.created.is_empty() || self.state == OrderState::Unobserved {
                info.created = next.created;
            }
            info.updated = next.updated;
            info.display_fields = next.display_fields;
            info.last_msg = next.last_msg;
        }
        if !facts && old == &info {
            return Ok(Change::Unchanged);
        }
        self.verified_update = verified_update;
        self.average_disputed = disputed;
        if submitted {
            self.submitted = true;
        }
        self.close_today = self.close_today.or(today);
        self.close = self.close.or(close);
        self.info = info;
        self.state = state;
        Ok(if facts {
            Change::Facts
        } else {
            Change::Display
        })
    }

    // 实盘成交已经由 Account 按交易所身份去重，重复快照只会带回同一实体。
    pub(crate) fn attach(&mut self, key: FillKey, trade: Shared<Trade>) {
        if !self.fills.iter().any(|(_, old)| old.same(&trade)) {
            self.fills.push((key, trade));
        }
    }
    pub(crate) fn fill_row(&self, key: &FillKey, trade: &Trade) -> TradeRow {
        let mut row = trade.row(key);
        if let Some(rate) = &self.info.conversion {
            row.2.conversion = Some(rate.clone());
        }
        row
    }
    pub(crate) fn trades(&self) -> Vec<TradeRow> {
        self.fills
            .iter()
            .map(|(id, trade)| self.fill_row(id, &trade.read()))
            .collect()
    }

    // 只有已验证、按成交编号去重的逐笔会被关联到订单。
    fn fill_totals(&self) -> (f64, f64) {
        self.fills
            .iter()
            .fold((0., 0.), |(qty, amount), (_, trade)| {
                let t = trade.read();
                (qty + t.fields.2, amount + t.fields.2 * t.fields.3)
            })
    }

    pub fn traded(&self) -> f64 {
        self.fill_totals().0
    }

    pub(crate) fn view(&self) -> OrderView {
        self.progress(self.traded())
    }

    fn progress(&self, traded: f64) -> OrderView {
        let mut view = self.state.view(self.info.volume, traded);
        if self.submitted && self.state == OrderState::Unobserved {
            view.status = SUBMITTED;
        }
        view
    }

    pub fn effective(&self) -> f64 {
        self.view().effective
    }

    pub fn evidence(&self, key: &Key) -> crate::execution::Evidence {
        let o = &self.info;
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
        self.state.terminal()
    }

    pub fn status(&self) -> &'static str {
        self.view().status
    }

    pub fn row(&self, key: &Key) -> OrderRow {
        let totals = self.fill_totals();
        let view = self.progress(totals.0);
        let mut info = self.info.clone();
        let avg = average(totals, view.effective);
        if info.avg_from_trades || avg.is_some() {
            info.avg_price = avg.unwrap_or_default();
            info.avg_from_trades = avg.is_some();
        }
        OrderRow {
            key: key.clone(),
            info,
            status: view.status.into(),
            filled: view.effective,
        }
    }

    // 首次回报可能只含更新时间。仅对同一终态委托采用补查的更早创建时间，
    // 并只供当日委托展示，不改变实时状态、执行计时或归档。
    pub(crate) fn confirm_creation(&mut self, row: &OrderRow) {
        let (old, info) = (&self.info, &row.info);
        if self.queried_creation.is_some()
            || !self.terminal()
            || old.created != old.updated
            || info.created == old.created
            || info.updated != old.updated
            || !info.same_client_order(old)
            || info.volume != old.volume
            || info.price != old.price
            || row.status != self.status()
            || row.filled != self.state.reported()
            || info.exchange_time != old.exchange_time
            || info.exchange_time.as_ref() != Some(&info.updated)
        {
            return;
        }
        if let (Ok(created), Ok(updated)) = (
            chrono::DateTime::parse_from_rfc3339(&info.created),
            chrono::DateTime::parse_from_rfc3339(&info.updated),
        ) {
            if created.timestamp() > 0 && created < updated {
                self.queried_creation = Some(info.created.clone());
            }
        }
    }

    pub(crate) fn activity_row(&self, key: &Key) -> OrderRow {
        let mut row = self.row(key);
        if let Some(created) = &self.queried_creation {
            row.info.created.clone_from(created);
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
        // 实时单已从关联逐笔计算均价，历史窗口只补充没有关联逐笔的订单。
        let pending: Vec<_> = rows
            .iter_mut()
            .filter(|row| {
                row.filled > 0.
                    && !(row.info.avg_price > 0. && row.info.avg_price.is_finite())
                    && account
                        .orders
                        .get(&row.key)
                        .is_none_or(|o| o.read().fills.is_empty())
            })
            .collect();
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
        for row in pending {
            let info = &mut row.info;
            let k = (
                row.key.0.clone(),
                row.key.1.clone(),
                info.trading_day.clone(),
                info.exchange_id.clone(),
            );
            if let Some(avg) = totals.get(&k).and_then(|total| average(*total, row.filled)) {
                info.avg_price = avg;
                info.avg_from_trades = true;
            }
        }
    }
}
