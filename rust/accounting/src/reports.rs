//! 同一交易会话内，委托只提供累计量和冻结变化，唯一逐笔才改变持仓。
use crate::activity::{Activity, Order, Shared, Trade, TradeRow};
use crate::session::FillKey;
use crate::{AccountLedger, Holding, Leg, LiveLedger, Offset};
use std::collections::{hash_map::Entry, HashMap};

type OrderKey = (String, String);
/// 快照与实时回报使用同一逐笔身份，额外的方向和开平只用于核对持仓变化。
pub type ConfirmedFill = (TradeRow, (bool, bool));

use crate::execution::same_fill as same;

#[derive(Default, PartialEq, Eq, Clone, Copy)]
pub enum Status {
    #[default]
    Pending,
    Active,
    Canceled,
    Closed,
}

impl Order {
    fn status(&self) -> Status {
        if !self.reported {
            Status::Pending
        } else if self.fields.4 == "已撤销" {
            Status::Canceled
        } else if self.terminal() {
            Status::Closed
        } else {
            Status::Active
        }
    }
    pub(crate) fn signed(&self, volume: f64) -> f64 {
        if self.fields.0 == "BUY" {
            volume
        } else {
            -volume
        }
    }

    pub(crate) fn frozen(&self) -> f64 {
        if self.status() == Status::Active && self.close.is_some() {
            self.remaining()
        } else {
            0.
        }
    }

    fn aligned(&self) -> bool {
        self.status() != Status::Pending && same(self.fields.5, self.traded())
    }

    fn replacement(&self) -> Option<(f64, f64)> {
        (self.submitted && self.status() == Status::Canceled && self.aligned())
            .then_some((self.effective(), (self.remaining() - self.replaced).max(0.)))
    }
}

/// 会话账本。资金是最近一次柜台观测，估值的权益基准只随完整持仓快照切换。
#[derive(Default)]
pub struct Account {
    pub live: Option<LiveLedger>,
    pub(crate) orders: HashMap<OrderKey, Shared<Order>>,
    // 快照先于委托时只保留成交索引，不能凭一笔历史成交虚构待报单。
    unbound: HashMap<OrderKey, Vec<FillKey>>,
    pub(crate) trades: HashMap<FillKey, Shared<Trade>>,
    // 柜台已返回更高的当日累计量，但无法取得覆盖明细时仍要拒绝后续旧快照。
    high_water: Option<f64>,
    pub invalid: bool,
    pub revision: u64,
}

impl Account {
    // 仿真撮合器没有渠道连接，委托和成交仅写入本次仿真的独立账户。
    pub(crate) fn simulated_order(
        &mut self,
        row: crate::activity::OrderRow,
    ) -> crate::resident::LedgerResult<Shared<Order>> {
        let (key, mut fields, extra) = row;
        let entity = self.entity(&key);
        let mut old = entity.write();
        if !old.terminal() || crate::activity::terminal(&fields.4) {
            if fields.5 < old.fields.5 {
                fields.5 = old.fields.5;
                fields.6 = old.fields.6;
            }
            let next = Order::merge(Some(&old), fields, extra)?;
            old.update(next);
        }
        drop(old);
        Ok(entity)
    }

    pub(crate) fn simulated_trade(
        &mut self,
        (key, fields, extra): crate::activity::TradeRow,
    ) -> bool {
        let order_key = (key.0.clone(), fields.0.clone());
        if key.3.is_empty() {
            if self.orders.get(&order_key).is_some_and(|o| {
                o.read().fills.iter().any(|(_, t)| {
                    let old = t.read();
                    old.fields.1 == fields.1 && old.fields.2 == fields.2 && old.fields.3 == fields.3
                })
            }) {
                return false;
            }
        } else if self.trades.contains_key(&key) {
            return false;
        }
        let trade = Shared::new(Trade {
            fields,
            extra,
            version: 0,
            booked: true,
            delivered: true,
        });
        if !key.3.is_empty() {
            self.trades.insert(key.clone(), trade.clone());
        }
        self.entity(&order_key).write().attach(key, trade);
        true
    }

    pub fn disconnect(&mut self) {
        *self = Self {
            invalid: true,
            revision: self.revision + 1,
            ..Self::default()
        };
    }

    pub fn invalidate(&mut self) {
        self.invalid = true;
        self.revision += 1;
    }

    pub(crate) fn valid_live(&self) -> Option<&LiveLedger> {
        self.live.as_ref().filter(|_| !self.invalid)
    }

    pub fn valid(&self) -> bool {
        self.valid_live().is_some()
    }

    fn ready_live(&self) -> Option<&LiveLedger> {
        self.valid_live().filter(|_| !self.reconciling())
    }

    fn readable_live(&self, symbol: Option<&str>) -> Option<&LiveLedger> {
        self.ready_live().filter(|_| self.settled(symbol))
    }

    pub fn readable_legs(
        &self,
        symbol: Option<&str>,
    ) -> Option<impl Iterator<Item = &Leg<Holding>>> {
        let live = self.readable_live(symbol)?;
        let legs = &live.book().legs;
        let (all, selected): (&[_], &[_]) = match symbol {
            Some(s) => (&[], live.indices(s)),
            None => (legs, &[]),
        };
        Some(all.iter().chain(selected.iter().map(move |&i| &legs[i])))
    }

    pub fn readable(&self, symbol: Option<&str>) -> bool {
        self.readable_live(symbol).is_some()
    }

    pub fn settled(&self, symbol: Option<&str>) -> bool {
        self.orders
            .iter()
            .all(|((name, _), o)| symbol.is_some_and(|s| s != name) || o.read().aligned())
    }

    pub fn order_ready(&self, key: &OrderKey) -> bool {
        self.ready_live().is_some()
            && self.orders.get(key).is_some_and(|o| {
                let o = o.read();
                o.terminal() && o.aligned()
            })
    }

    pub fn replacement(&self, key: &OrderKey) -> Option<(f64, f64)> {
        self.ready_live()?;
        self.orders.get(key)?.read().replacement()
    }

    /// 在原生发送的临界区内登记新单并占用原单的剩余量，拆单共享同一额度。
    pub fn submit(&mut self, key: OrderKey, volume: f64, parent: Option<(String, f64)>) -> bool {
        if self.invalid
            || self.reconciling()
            || self.orders.iter().any(|((symbol, _), o)| {
                symbol == &key.0 && {
                    let o = o.read();
                    o.terminal() && !o.aligned()
                }
            })
            || self.orders.contains_key(&key)
            || !volume.is_finite()
            || volume <= 0.
        {
            return false;
        }
        if let Some((id, expected)) = parent {
            let parent = (key.0.clone(), id);
            let Some((filled, remaining)) = self.replacement(&parent) else {
                return false;
            };
            if filled != expected || volume > remaining {
                return false;
            }
            self.orders.get_mut(&parent).unwrap().write().replaced += volume;
        }
        let mut order = Order::default();
        order.fields.2 = volume;
        order.submitted = true;
        self.orders.insert(key, Shared::new(order));
        self.revision += 1;
        true
    }

    /// 只处理柜台同步明确拒绝。超时或连接中断不能释放额度。
    pub fn not_sent(&mut self, key: OrderKey, parent: Option<String>) {
        if !self.orders.get(&key).is_some_and(|o| {
            let o = o.read();
            o.status() == Status::Pending && o.traded() == 0.
        }) {
            return;
        }
        let volume = self.orders.remove(&key).unwrap().read().fields.2;
        if let Some(id) = parent {
            if let Some(old) = self.orders.get_mut(&(key.0, id)) {
                old.write().replaced -= volume;
            }
        }
        self.revision += 1;
    }

    pub(crate) fn entity(&mut self, key: &OrderKey) -> Shared<Order> {
        let entity = self.orders.entry(key.clone()).or_default().clone();
        if let Some(keys) = self.unbound.remove(key) {
            for k in keys {
                let trade = self.trades[&k].clone();
                entity.write().attach(k, trade);
            }
        }
        entity
    }
    // 同一 SDK 委托的交易所编号可能先于客户端编号到达。转移索引和成交引用，不再次记账。
    pub(crate) fn bind_alias(
        &mut self,
        old: &OrderKey,
        key: &OrderKey,
    ) -> crate::resident::LedgerResult<()> {
        if old == key {
            return Ok(());
        }
        if self.unbound.contains_key(old) {
            self.entity(old);
        }
        let Some(source) = self.orders.remove(old) else {
            return Ok(());
        };
        if let Some(target) = self.orders.get(key) {
            let mut from = source.write();
            let mut to = target.write();
            if from.reported && to.reported && (from.frozen() > 0. || to.frozen() > 0.) {
                drop(to);
                drop(from);
                self.orders.insert(old.clone(), source);
                self.invalidate();
                return Err(crate::resident::runtime("同一委托出现两份冻结，需重新核对"));
            }
            if (from.reported && !to.reported)
                || (from.terminal() && !to.terminal())
                || from.fields.5 > to.fields.5
            {
                to.fields = std::mem::take(&mut from.fields);
                to.extra = std::mem::take(&mut from.extra);
                to.close = from.close;
                to.reported = from.reported;
                to.revision += 1;
            }
            for (id, t) in from.fills.drain(..) {
                t.write().fields.0.clone_from(&key.1);
                if id.3.is_empty() || !to.fills.iter().any(|(k, _)| *k == id) {
                    to.attach(id, t);
                }
            }
        } else {
            for (_, trade) in &source.read().fills {
                trade.write().fields.0.clone_from(&key.1);
            }
            self.orders.insert(key.clone(), source);
        }
        Ok(())
    }

    // 发送回执无法确认冻结或成交。原生预留的数量只能由正式回报核对。
    pub(crate) fn observe_submission(
        &mut self,
        key: &OrderKey,
        order: Order,
        submitted: bool,
    ) -> bool {
        let native = self.orders.contains_key(key);
        let entity = self.entity(key);
        let mut o = entity.write();
        if o.reported || (o.submitted && o.fields.2 != order.fields.2) || order.fields.5 != 0. {
            drop(o);
            self.invalidate();
            return false;
        }
        o.reported = submitted && !native && order.fields.4 == "已报";
        o.update(order);
        true
    }

    pub(crate) fn apply_report(
        &mut self,
        key: &OrderKey,
        next: Order,
        close: Option<i8>,
        queried: bool,
    ) -> bool {
        let volume = next.fields.2;
        let filled = next.fields.5;
        let status = if next.fields.4 == "已撤销" {
            Status::Canceled
        } else if next.terminal() {
            Status::Closed
        } else {
            Status::Active
        };
        let entity = self.entity(key);
        let mut order = entity.write();
        if order.reported
            && (order.fields.0 != next.fields.0
                || !same(order.fields.2, volume)
                || order.close.zip(close).is_some_and(|(old, new)| old != new))
        {
            self.invalidate();
            return false;
        }
        if filled < order.fields.5 {
            return false;
        }
        if order.terminal() && status == Status::Active {
            // 迟到的活跃委托不能复活旧单；若累计反而更高，原终态已不可信。
            if filled > order.fields.5 {
                self.invalidate();
            }
            return false;
        }
        if (order.status() == status || order.terminal())
            && order.fields.5 == filled
            && order.fields.2 == volume
            && (order.close.is_some() || close.is_none())
        {
            if order.status() != status {
                return false;
            }
            if !order.same(&next) {
                order.update(next);
            }
            return true;
        }
        let first_close = order.close.is_none();
        let before = order.frozen();
        let side = order.close.or(close);
        if !volume.is_finite()
            || !filled.is_finite()
            || filled < 0.
            || (filled + order.replaced > volume && !same(filled + order.replaced, volume))
            || (order.submitted && volume != order.fields.2 && status != Status::Closed)
        {
            self.invalid = true;
        }
        order.reported = true;
        order.update(next);
        order.close = side;
        self.revision += 1;
        let mut change = order.frozen() - before;
        drop(order);
        if let (Some(live), Some(sign)) = (&mut self.live, side) {
            if queried && first_close && change > 0. {
                // 首次查到的挂单可能已冻结在柜台基准里，只补超出基准的部分。
                let known: f64 = self
                    .orders
                    .iter()
                    .filter(|((symbol, _), o)| symbol == &key.0 && o.read().close == side)
                    .map(|(_, o)| o.read().frozen())
                    .sum();
                change = change.min((known - live.frozen(&key.0, sign)).max(0.));
            }
            if change != 0. {
                live.freeze(&key.0, sign, change);
            }
        }
        true
    }

    /// 按合约和持仓方向核对新增逐笔。成交列表已经更新时，持仓仍可能停留在上一帧。
    fn confirm(
        &mut self,
        book: &AccountLedger,
        traded: Option<f64>,
        fills: Vec<ConfirmedFill>,
        activity: &mut Activity,
    ) -> bool {
        let mut receipts = HashMap::with_capacity(fills.len());
        let mut totals = HashMap::<OrderKey, f64>::new();
        let mut changes = HashMap::<(String, bool), f64>::new();
        for ((key, fields, extra), (long, opening)) in fills {
            let qty = fields.2;
            if key.3.is_empty() || fields.0.is_empty() || !crate::activity::valid_fill(&fields) {
                return false;
            }
            if let Some(old) = self.trades.get(&key) {
                let stored = old.read();
                if stored.fields.0 != fields.0 || !same(stored.fields.2, qty) {
                    return false;
                }
            } else {
                *changes.entry((key.0.clone(), long)).or_default() +=
                    if opening { qty } else { -qty };
            }
            *totals.entry((key.0.clone(), fields.0.clone())).or_default() += qty;
            if receipts.insert(key, (fields, extra)).is_some() {
                return false;
            }
        }
        if !self.trades.keys().all(|id| receipts.contains_key(id))
            || !self.confirm_totals(traded, &totals)
            // CTP 在采纳前已按合约、方向、开平和量额核对。
            || (traded.is_none() && !self.confirm_positions(book, changes))
        {
            return false;
        }
        // 整份核对通过后才接纳新增逐笔。历史先到时原地转为已记账实体。
        for (id, (fields, extra)) in receipts {
            let Entry::Vacant(slot) = self.trades.entry(id.clone()) else {
                continue;
            };
            let key = (id.0.clone(), fields.0.clone());
            let trade = Trade {
                fields,
                extra,
                version: 0,
                booked: true,
                delivered: false,
            };
            let entity = if let Some(old) = activity.trades.get(&id) {
                *old.write() = trade;
                activity.version += 1;
                old.clone()
            } else {
                Shared::new(trade)
            };
            if let Some(order) = self.orders.get(&key) {
                order.write().attach(id, entity.clone());
            } else {
                self.unbound.entry(key).or_default().push(id);
            }
            slot.insert(entity);
        }
        true
    }

    fn confirm_totals(&self, traded: Option<f64>, totals: &HashMap<OrderKey, f64>) -> bool {
        traded.is_none_or(|n| same(n, totals.values().sum()))
            && self.orders.iter().all(|(key, o)| {
                let o = o.read();
                o.status() != Status::Pending && same(o.fields.5, *totals.get(key).unwrap_or(&0.))
            })
    }

    fn confirm_positions(
        &self,
        next: &AccountLedger,
        mut changes: HashMap<(String, bool), f64>,
    ) -> bool {
        let Some(live) = &self.live else { return true };
        for leg in &live.book().legs {
            *changes
                .entry((leg.symbol.clone(), leg.sign > 0))
                .or_default() += leg.position.qty;
        }
        for leg in &next.legs {
            let qty = changes
                .remove(&(leg.symbol.clone(), leg.sign > 0))
                .unwrap_or(0.);
            if !same(leg.position.qty, qty) {
                return false;
            }
        }
        changes.values().all(|n| *n == 0.)
    }

    pub fn defer(&mut self, total: f64) {
        self.high_water = Some(self.high_water.unwrap_or_default().max(total));
        self.revision += 1;
    }

    pub fn reconciling(&self) -> bool {
        self.high_water.is_some()
    }

    pub fn sync_wallet(
        &mut self,
        cash: (f64, f64),
        rows: &[crate::WalletRow],
        times: HashMap<crate::WalletKey, i64>,
    ) -> bool {
        if let Some(live) = &mut self.live {
            if !live.wallet_baseline(rows, &times) {
                return false;
            }
        }
        self.rebase(
            AccountLedger::new(cash.0, Vec::with_capacity(rows.len())),
            cash.1,
            None,
        );
        self.live.as_mut().unwrap().wallet.latest.extend(times);
        self.invalid = false;
        true
    }

    fn rebase(&mut self, book: AccountLedger, available: f64, traded: Option<f64>) {
        match &mut self.live {
            Some(live) => live.rebase(book, available, traded),
            None => self.live = Some(LiveLedger::new(book, available, traded)),
        }
    }

    pub fn forget_order(&mut self, key: &OrderKey) {
        if self.orders.get(key).is_some_and(|o| !o.read().submitted) {
            let order = self.orders.remove(key).unwrap();
            let keys: Vec<_> = order
                .read()
                .fills
                .iter()
                .filter(|(_, t)| t.read().booked)
                .map(|(k, _)| k.clone())
                .collect();
            if !keys.is_empty() {
                self.unbound.insert(key.clone(), keys);
            }
        }
    }

    // 只有首次到达且尚未被快照覆盖的成交需要改仓。其余返回是否仍需向上交付。
    fn record(&mut self, key: &OrderKey, row: &TradeRow) -> Result<&mut LiveLedger, bool> {
        let (id, fields, extra) = row;
        let qty = fields.2;
        let t = match self.trades.entry(id.clone()) {
            Entry::Occupied(entry) => {
                let mut old = entry.get().write();
                if old.fields.0 != key.1 || !same(old.fields.2, qty) {
                    self.invalid = true;
                    self.revision += 1;
                }
                return Err(!std::mem::replace(&mut old.delivered, true));
            }
            Entry::Vacant(entry) => entry
                .insert(Shared::new(Trade {
                    fields: fields.clone(),
                    extra: extra.clone(),
                    version: 0,
                    booked: true,
                    delivered: true,
                }))
                .clone(),
        };
        self.revision += 1;
        let entity = self.entity(key);
        let mut order = entity.write();
        let before = order.frozen();
        order.attach(id.clone(), t);
        let Some(live) = &mut self.live else {
            return Err(true);
        };
        let occupied = order.traded() + order.replaced;
        if order.submitted && occupied > order.fields.2 && !same(occupied, order.fields.2) {
            self.invalid = true;
        }
        let change = order.frozen() - before;
        if let Some(close) = order.close {
            if change != 0. {
                live.freeze(&key.0, close, change);
            }
        }
        Ok(live)
    }

    /// 返回是否首次收到该笔成交。即使账本失效，原始成交仍须交给上层审计。
    pub fn trade(
        &mut self,
        key: OrderKey,
        row: &TradeRow,
        side: Option<(i8, Offset)>,
        unit: Option<f64>,
        freeze_open: bool,
    ) -> bool {
        let live = match self.record(&key, row) {
            Ok(live) => live,
            Err(deliver) => return deliver,
        };
        let (qty, price) = (row.1 .2, row.1 .3);
        let Some((sign, offset)) = side else {
            self.invalid = true;
            return true;
        };
        let unit = unit.or_else(|| {
            live.indices(&key.0)
                .iter()
                .find_map(|&i| live.book().legs[i].data.unit)
        });
        if unit.is_none_or(|v| !v.is_finite() || v <= 0.)
            || !live.apply(&key.0, sign, qty, price, offset, unit)
        {
            self.invalid = true;
        } else if freeze_open && matches!(offset, Offset::Open { .. }) {
            live.freeze(&key.0, sign, qty);
        }
        true
    }

    pub fn wallet_trade(
        &mut self,
        key: OrderKey,
        row: &TradeRow,
        buy: bool,
        side: Option<bool>,
        time: i64,
        asset: String,
    ) -> bool {
        let change = if buy { row.1 .2 } else { -row.1 .2 };
        let price = row.1 .3;
        let live = match self.record(&key, row) {
            Ok(live) => live,
            Err(deliver) => return deliver,
        };
        if time <= 0 || !live.wallet_fill((key.0, side), time, change, price, asset) {
            self.invalid = true;
        }
        true
    }

    pub fn missing_orders(&self) -> Vec<&OrderKey> {
        self.orders
            .iter()
            .filter(|(_, o)| {
                let o = o.read();
                o.fields.5 > o.traded() && !o.aligned()
            })
            .map(|(key, _)| key)
            .collect()
    }

    fn traded(&self) -> f64 {
        self.live
            .as_ref()
            .and_then(|live| live.traded)
            .unwrap_or_default()
    }

    pub fn needs_fills(&self, total: f64) -> bool {
        self.reconciling()
            || (self.invalid && self.live.is_some())
            || !self.settled(None)
            || total > self.traded()
    }

    /// 采纳整份观测或保留原账本。不能按未核对的累计量抵扣下一笔回报。
    pub fn sync(
        &mut self,
        book: AccountLedger,
        available: f64,
        traded: Option<f64>,
        confirmed: Option<Vec<ConfirmedFill>>,
        activity: &mut Activity,
    ) -> bool {
        let total = traded.unwrap_or_default();
        if !book.balance.is_finite()
            || !available.is_finite()
            || total < self.traded()
            || self.high_water.is_some_and(|n| total < n)
        {
            return false;
        }
        let aligned = match confirmed {
            Some(fills) => self.confirm(&book, traded, fills, activity),
            None => {
                !self.needs_fills(total)
                    && self
                        .live
                        .as_ref()
                        .is_none_or(|live| live.book().matches(&book))
            }
        };
        if !aligned {
            self.defer(total);
            return false;
        }
        self.rebase(book, available, traded);
        self.high_water = None;
        self.invalid = false;
        self.revision += 1;
        true
    }
}

impl Account {
    pub(crate) fn outstanding(&self, key: &OrderKey, buy: bool) -> f64 {
        let Some(entity) = self.orders.get(key) else {
            return 0.;
        };
        let o = entity.read();
        if o.terminal() || (o.fields.0 == "BUY") != buy {
            0.
        } else {
            o.remaining()
        }
    }
}
