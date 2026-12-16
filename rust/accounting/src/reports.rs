//! 同一交易会话内，委托只提供累计量和冻结变化，唯一逐笔才改变持仓。
use crate::{AccountLedger, Holding, Leg, LiveLedger, Offset};
use std::collections::{hash_map::Entry, HashMap};

type TradeKey = (String, String, String);
type OrderKey = (String, String);
/// 合约、委托、交易所、成交编号、数量、持仓方向及开平。
pub type ConfirmedFill = (String, String, String, String, f64, (bool, bool));

struct Receipt {
    order: String,
    qty: f64,
    delivered: bool,
}

fn same(a: f64, b: f64) -> bool {
    (a - b).abs() <= f64::EPSILON * 16. * a.abs().max(b.abs())
}

#[derive(Default, PartialEq, Eq, Clone, Copy)]
pub enum Status {
    #[default]
    Pending,
    Active,
    Canceled,
    Closed,
}

#[derive(Default)]
struct Order {
    status: Status,
    volume: f64,
    filled: f64,
    traded: f64,
    close: Option<i8>,
    submitted: bool,
    replaced: f64,
}

impl Order {
    fn terminal(&self) -> bool {
        matches!(self.status, Status::Canceled | Status::Closed)
    }

    fn frozen(&self) -> f64 {
        if self.status == Status::Active && self.close.is_some() {
            (self.volume - self.filled.max(self.traded)).max(0.)
        } else {
            0.
        }
    }

    fn aligned(&self) -> bool {
        self.status != Status::Pending && same(self.filled, self.traded)
    }

    fn replacement(&self) -> Option<(f64, f64)> {
        (self.submitted && self.status == Status::Canceled && self.aligned())
            .then_some((self.filled, self.volume - self.filled - self.replaced))
    }
}

/// 会话账本。资金是最近一次柜台观测，估值的权益基准只随完整持仓快照切换。
#[derive(Default)]
pub struct Account {
    pub live: Option<LiveLedger>,
    orders: HashMap<OrderKey, Order>,
    // 成交查询先于委托首次出现时，累计量保留到对应委托到达。
    unbound: HashMap<OrderKey, f64>,
    trades: HashMap<TradeKey, Receipt>,
    // 柜台已返回更高的当日累计量，但无法取得覆盖明细时仍要拒绝后续旧快照。
    high_water: Option<f64>,
    pub invalid: bool,
    pub revision: u64,
}

impl Account {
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

    fn valid_live(&self) -> Option<&LiveLedger> {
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
            .all(|((name, _), o)| symbol.is_some_and(|s| s != name) || o.aligned())
    }

    pub fn order_ready(&self, key: &OrderKey) -> bool {
        self.ready_live().is_some()
            && self
                .orders
                .get(key)
                .is_some_and(|o| o.terminal() && o.aligned())
    }

    pub fn replacement(&self, key: &OrderKey) -> Option<(f64, f64)> {
        self.ready_live()?;
        self.orders.get(key)?.replacement()
    }

    /// 在原生发送的临界区内登记新单并占用原单的剩余量，拆单共享同一额度。
    pub fn submit(&mut self, key: OrderKey, volume: f64, parent: Option<(String, f64)>) -> bool {
        if self.invalid
            || self.reconciling()
            || self
                .orders
                .iter()
                .any(|((symbol, _), o)| symbol == &key.0 && o.terminal() && !o.aligned())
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
            self.orders.get_mut(&parent).unwrap().replaced += volume;
        }
        self.orders.insert(
            key,
            Order {
                volume,
                submitted: true,
                ..Order::default()
            },
        );
        self.revision += 1;
        true
    }

    /// 只处理柜台同步明确拒绝。超时或连接中断不能释放额度。
    pub fn not_sent(&mut self, key: OrderKey, parent: Option<String>) {
        if !self
            .orders
            .get(&key)
            .is_some_and(|o| o.status == Status::Pending && o.traded == 0.)
        {
            return;
        }
        let volume = self.orders.remove(&key).unwrap().volume;
        if let Some(id) = parent {
            if let Some(old) = self.orders.get_mut(&(key.0, id)) {
                old.replaced -= volume;
            }
        }
        self.revision += 1;
    }

    pub fn order(
        &mut self,
        key: OrderKey,
        volume: f64,
        filled: f64,
        status: Status,
        close: Option<i8>,
        queried: bool,
    ) -> bool {
        let order = self.orders.entry(key.clone()).or_insert_with(|| Order {
            traded: self.unbound.remove(&key).unwrap_or_default(),
            ..Order::default()
        });
        if filled < order.filled {
            return false;
        }
        if order.terminal() && status == Status::Active {
            // 迟到的活跃委托不能复活旧单；若累计反而更高，原终态已不可信。
            if filled > order.filled {
                self.invalidate();
            }
            return false;
        }
        if (order.status == status || order.terminal())
            && order.filled == filled
            && order.volume == volume
            && (order.close.is_some() || close.is_none())
        {
            return order.status == status;
        }
        let first_close = order.close.is_none();
        let before = order.frozen();
        let side = order.close.or(close);
        if !volume.is_finite()
            || !filled.is_finite()
            || filled < 0.
            || filled + order.replaced > volume
            || (order.submitted && volume != order.volume && status != Status::Closed)
        {
            self.invalid = true;
        }
        order.status = status;
        order.volume = volume;
        order.filled = filled;
        order.close = side;
        self.revision += 1;
        let mut change = order.frozen() - before;
        if let (Some(live), Some(sign)) = (&mut self.live, side) {
            if queried && first_close && change > 0. {
                // 首次查到的挂单可能已冻结在柜台基准里，只补超出基准的部分。
                let known: f64 = self
                    .orders
                    .iter()
                    .filter(|((symbol, _), o)| symbol == &key.0 && o.close == side)
                    .map(|(_, o)| o.frozen())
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
    ) -> bool {
        let mut receipts = HashMap::with_capacity(fills.len());
        let mut totals = HashMap::<OrderKey, f64>::new();
        let mut changes = HashMap::<(String, bool), f64>::new();
        for (symbol, order, exchange, id, qty, (long, opening)) in fills {
            if id.is_empty() || order.is_empty() || !qty.is_finite() || qty <= 0. {
                return false;
            }
            let key = (symbol.clone(), exchange, id);
            let old = self.trades.get(&key);
            if let Some(old) = old {
                if old.order != order || !same(old.qty, qty) {
                    return false;
                }
            } else {
                *changes.entry((symbol.clone(), long)).or_default() +=
                    if opening { qty } else { -qty };
            }
            let receipt = Receipt {
                order: order.clone(),
                qty,
                delivered: old.is_some_and(|r| r.delivered),
            };
            if receipts.insert(key, receipt).is_some() {
                return false;
            }
            *totals.entry((symbol, order)).or_default() += qty;
        }
        if !self.trades.keys().all(|id| receipts.contains_key(id))
            || !self.confirm_totals(traded, &totals)
            // CTP 在适配层按合约、方向、开平和成交量额核过柜台快照。
            || (traded.is_none() && !self.confirm_positions(book, changes))
        {
            return false;
        }
        for (key, order) in &mut self.orders {
            order.traded = totals.remove(key).unwrap_or_default();
        }
        self.unbound = totals;
        self.trades = receipts;
        true
    }

    fn confirm_totals(&self, traded: Option<f64>, totals: &HashMap<OrderKey, f64>) -> bool {
        traded.is_none_or(|n| same(n, totals.values().sum()))
            && self.orders.iter().all(|(key, o)| {
                o.status != Status::Pending && same(o.filled, *totals.get(key).unwrap_or(&0.))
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
        if self.orders.get(key).is_some_and(|o| !o.submitted) {
            self.orders.remove(key);
        }
    }

    // 只有首次到达且尚未被快照覆盖的成交需要改仓。其余返回是否仍需向上交付。
    fn record(
        &mut self,
        key: &OrderKey,
        identity: (String, String),
        fill: (f64, f64),
    ) -> Result<&mut LiveLedger, bool> {
        let id = (key.0.clone(), identity.0, identity.1);
        let (qty, price) = fill;
        match self.trades.entry(id) {
            Entry::Occupied(mut entry) => {
                let old = entry.get_mut();
                if old.order != key.1 || !same(old.qty, qty) {
                    self.invalid = true;
                    self.revision += 1;
                }
                return Err(!std::mem::replace(&mut old.delivered, true));
            }
            Entry::Vacant(entry) => {
                entry.insert(Receipt {
                    order: key.1.clone(),
                    qty,
                    delivered: true,
                });
            }
        }
        self.revision += 1;
        if !qty.is_finite() || qty <= 0. || !price.is_finite() || price <= 0. {
            self.invalid = true;
            return Err(true);
        }
        let order = self.orders.entry(key.clone()).or_insert_with(|| Order {
            traded: self.unbound.remove(key).unwrap_or_default(),
            ..Order::default()
        });
        let before = order.frozen();
        order.traded += qty;
        let Some(live) = &mut self.live else {
            return Err(true);
        };
        if order.submitted && order.traded + order.replaced > order.volume {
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
        identity: (String, String),
        fill: (f64, f64),
        side: Option<(i8, Offset)>,
        unit: Option<f64>,
        freeze_open: bool,
    ) -> bool {
        let live = match self.record(&key, identity, fill) {
            Ok(live) => live,
            Err(deliver) => return deliver,
        };
        let (qty, price) = fill;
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
        id: String,
        fill: (f64, f64),
        side: Option<bool>,
        time: i64,
        rate: f64,
    ) -> bool {
        let (change, price) = fill;
        let live = match self.record(&key, ("wallet".into(), id), (change.abs(), price)) {
            Ok(live) => live,
            Err(deliver) => return deliver,
        };
        if time <= 0
            || !rate.is_finite()
            || rate < 0.
            || !live.wallet_fill((key.0, side), time, change, price, rate)
        {
            self.invalid = true;
        }
        true
    }

    pub fn missing_orders(&self) -> Vec<&OrderKey> {
        self.orders
            .iter()
            .filter(|(_, o)| o.filled > o.traded && !o.aligned())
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
            Some(fills) => self.confirm(&book, traded, fills),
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
    pub(crate) fn outstanding(&self, key: &OrderKey, submitted: f64) -> f64 {
        match self.orders.get(key) {
            Some(o) if o.terminal() => 0.,
            Some(o) => (o.volume - o.filled.max(o.traded)).max(0.),
            None => submitted,
        }
    }
}
