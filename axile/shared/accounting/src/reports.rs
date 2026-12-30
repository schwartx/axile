//! 同一交易会话内，委托只提供累计量和冻结变化，唯一逐笔才改变持仓。
use crate::activity::{Activity, Order, Shared, Trade, TradeRow};
use crate::session::{FillKey, Source};
use crate::{AccountLedger, Holding, Leg, LiveLedger, Offset};
use std::collections::{HashMap, HashSet};

type OrderKey = (String, String);
/// 快照与实时回报使用同一逐笔身份，额外的方向和开平只用于核对持仓变化。
pub type ConfirmedFill = (TradeRow, (bool, bool));

use crate::execution::same_fill as same;

use crate::activity::{Observation, Terms};
use crate::order_state::{Conflict, FinishReason, Gap, OrderState};

impl Order {
    pub(crate) fn signed(&self, volume: f64) -> f64 {
        if self.observation.direction == crate::activity::BUY {
            volume
        } else {
            -volume
        }
    }

    // 本地确认发送后即占用可平量，早到的真实回报与回执共用同一份冻结。
    fn freezes(&self) -> bool {
        self.close.is_some()
            && !self.terminal()
            && (self.submitted || self.observation.state != OrderState::Unobserved)
    }

    fn can_resize(&self, next: &Observation) -> bool {
        self.replaced == 0.
            && next.price.is_finite()
            && next.price > 0.
            && next.state.reported() >= self.observation.state.reported()
            && match next.state {
                OrderState::Working(q) => q < next.volume,
                OrderState::Finished(FinishReason::Rejected, _) | OrderState::Unobserved => false,
                OrderState::Finished(..) => true,
            }
    }

    pub(crate) fn frozen(&self) -> f64 {
        if self.freezes() {
            self.remaining()
        } else {
            0.
        }
    }

    pub(crate) fn aligned(&self) -> bool {
        self.gap().is_none()
    }

    pub(crate) fn gap(&self) -> Option<Gap> {
        self.view().gap
    }

    fn replacement(&self) -> Option<(f64, f64)> {
        if !self.submitted
            || !matches!(
                self.observation.state,
                OrderState::Finished(FinishReason::Canceled, _)
            )
        {
            return None;
        }
        let fill = self.view();
        fill.gap
            .is_none()
            .then_some((fill.effective, (fill.remaining - self.replaced).max(0.)))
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
    booked_count: usize,
    // 只保留尚未取走的实体引用，补查不会推进记账序号。
    pub(crate) changed_trades: HashMap<FillKey, Shared<Trade>>,
    // 柜台已返回更高的当日累计量，但无法取得覆盖明细时仍要拒绝后续旧快照。
    high_water: Option<f64>,
    pub invalid: bool,
    pub revision: u64,
}

impl Account {
    pub fn reset_day(&mut self) {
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

    pub(crate) fn ready_live(&self) -> Option<&LiveLedger> {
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

    pub fn submit(&mut self, key: OrderKey, volume: f64, unit: Option<f64>) -> bool {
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
        let mut order = Order::default();
        order.unit = unit;
        order.observation.volume = volume;
        order.submitted = true;
        self.orders.insert(key, Shared::new(order));
        self.revision += 1;
        true
    }

    /// 只处理柜台同步明确拒绝。超时或连接中断不能释放额度。
    pub fn not_sent(&mut self, key: &OrderKey) -> bool {
        if !self.orders.get(key).is_some_and(|o| {
            let o = o.read();
            o.observation.state == OrderState::Unobserved && o.fills.is_empty()
        }) {
            return false;
        }
        self.orders.remove(key);
        self.revision += 1;
        true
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
            let before = to.frozen() + from.frozen();
            let side = to.close.or(from.close);
            let result = if (from.frozen() > 0. && to.frozen() > 0.)
                || to.close.zip(from.close).is_some_and(|(a, b)| a != b)
            {
                Err(Conflict::Terms)
            } else if from.observation.volume > 0. {
                to.observe(from.observation.clone(), Terms::Same)
            } else {
                Ok(false)
            };
            if result.is_err() {
                drop(to);
                drop(from);
                self.orders.insert(old.clone(), source);
                self.invalidate();
                return Err(crate::resident::runtime("同一委托的身份、冻结或回报不一致"));
            }
            to.close = side;
            to.unit = to.unit.or(from.unit);
            to.submitted |= from.submitted;
            to.close_today = to.close_today.or(from.close_today);
            for (id, t) in from.fills.drain(..) {
                t.write().fields.0.clone_from(&key.1);
                if id.3.is_empty() || !to.fills.iter().any(|(k, _)| *k == id) {
                    to.attach(id, t);
                }
            }
            let obs = &to.observation;
            if obs.volume > 0.
                && obs
                    .state
                    .validate(obs.volume, to.traded(), to.replaced)
                    .is_err()
            {
                self.invalid = true;
                return Err(crate::resident::runtime("关联后的成交量与委托不一致"));
            }
            if let (Some(live), Some(sign)) = (&mut self.live, side) {
                live.freeze(&key.0, sign, to.frozen() - before);
            }
        } else {
            for (_, trade) in &source.read().fills {
                trade.write().fields.0.clone_from(&key.1);
            }
            self.orders.insert(key.clone(), source);
        }
        Ok(())
    }

    pub(crate) fn apply_report(
        &mut self,
        key: &OrderKey,
        next: Observation,
        source: Source,
        terms: Terms,
    ) -> Result<bool, Conflict> {
        let close = match source {
            Source::Submission(Some(long)) => Some(crate::resident::sign(long)),
            _ => matches!(
                next.info.offset.as_str(),
                "CLOSE" | "CLOSETODAY" | "CLOSEYESTERDAY"
            )
            .then(|| crate::resident::sign(next.direction == crate::activity::SELL)),
        };
        let entity = self.entity(key);
        let mut order = entity.write();
        if order.close.zip(close).is_some_and(|(a, b)| a != b)
            || (matches!(source, Source::Submission(_))
                && order.observation.volume > 0.
                && !same(order.observation.volume, next.volume))
            || (terms == Terms::Amended && !order.can_resize(&next))
        {
            return Err(Conflict::Terms);
        }
        let first_close = order.close.is_none();
        let before = order.frozen();
        let prior = (
            order.observation.state,
            order.observation.volume,
            order.submitted,
        );
        let submitted = matches!(source, Source::Submission(_));
        let changed = order.observe(next, terms)?;
        if !changed && !submitted {
            return Ok(false);
        }
        order.submitted |= submitted;
        if prior
            == (
                order.observation.state,
                order.observation.volume,
                order.submitted,
            )
            && !(first_close && close.is_some())
        {
            return Ok(changed);
        }
        let side = order.close.or(close);
        order.close = side;
        self.revision += 1;
        let mut change = order.frozen() - before;
        drop(order);
        if let (Some(live), Some(sign)) = (&mut self.live, side) {
            if matches!(source, Source::Query { .. }) && first_close && change > 0. {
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
        Ok(true)
    }

    /// 按合约和持仓方向核对新增逐笔。成交列表已经更新时，持仓仍可能停留在上一帧。
    fn confirm(
        &mut self,
        book: &AccountLedger,
        traded: Option<f64>,
        fills: Vec<ConfirmedFill>,
        activity: &mut Activity,
    ) -> bool {
        let mut receipts = HashSet::with_capacity(fills.len());
        let mut totals = HashMap::<OrderKey, f64>::new();
        let mut changes = HashMap::<(String, bool), f64>::new();
        for (row, (long, opening)) in &fills {
            let (key, fields, ..) = row;
            let qty = fields.2;
            if key.3.is_empty() || fields.0.is_empty() || !crate::activity::valid_fill(fields) {
                return false;
            }
            let stored = self.trades.get(key).map(|t| t.read());
            if stored.as_ref().is_some_and(|t| !t.agrees(&row.1, &row.2)) {
                return false;
            }
            if traded.is_none() && stored.as_ref().is_none_or(|t| t.booked.is_none()) {
                *changes.entry((key.0.clone(), *long)).or_default() +=
                    if *opening { qty } else { -qty };
            }
            *totals.entry((key.0.clone(), fields.0.clone())).or_default() += qty;
            if !receipts.insert(key) {
                return false;
            }
        }
        if !self.trades.keys().all(|id| receipts.contains(id))
            || !self.confirm_totals(traded, &totals)
            // 柜台在采纳前已按合约、方向、开平和量额核对。
            || (traded.is_none() && !self.confirm_positions(book, changes))
        {
            return false;
        }
        // 整份核对通过后才接纳新增逐笔。历史先到时原地转为已记账实体。
        for (row, _) in fills {
            let id = &row.0;
            if !self.trades.contains_key(id) {
                if let Some(old) = activity.trades.get(id) {
                    *old.write() = Trade::from_row(&row);
                    activity.version += 1;
                    self.trades.insert(id.clone(), old.clone());
                }
            }
            let key = (id.0.clone(), row.1 .0.clone());
            let unit = self
                .orders
                .get(&key)
                .and_then(|o| o.read().unit)
                .or_else(|| {
                    book.legs
                        .iter()
                        .find(|leg| leg.symbol == id.0)
                        .and_then(|leg| leg.data.unit)
                });
            let Some(entity) = self.book_fill(&row, false, unit) else {
                continue;
            };
            if let Some(order) = self.orders.get(&key) {
                order.write().attach(row.0, entity);
            } else {
                self.unbound.entry(key).or_default().push(row.0);
            }
        }
        true
    }

    fn confirm_totals(&self, traded: Option<f64>, totals: &HashMap<OrderKey, f64>) -> bool {
        traded.is_none_or(|n| same(n, totals.values().sum()))
            && self.orders.iter().all(|(key, o)| {
                let o = o.read();
                o.observation
                    .state
                    .view(o.observation.volume, *totals.get(key).unwrap_or(&0.))
                    .gap
                    .is_none()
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
        balance: f64,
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
        let live = self.live.as_mut().unwrap();
        live.wallet.latest.extend(times);
        for ((symbol, _), order) in &self.orders {
            let o = order.read();
            let frozen = o.frozen();
            if let Some(side) = o.close.filter(|_| frozen > 0.) {
                live.freeze(symbol, side, frozen);
            }
        }
        live.update_wallet(balance, rows, None);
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
        // 回报退出近期列表后，成交缺口仍需按委托号补查。
        if self.orders.get(key).is_some_and(|o| {
            let order = o.read();
            !order.submitted && order.aligned()
        }) {
            let order = self.orders.remove(key).unwrap();
            let keys: Vec<_> = order
                .read()
                .fills
                .iter()
                .filter(|(_, t)| t.read().booked.is_some())
                .map(|(k, _)| k.clone())
                .collect();
            if !keys.is_empty() {
                self.unbound.insert(key.clone(), keys);
            }
        }
    }

    // 校准和实时入账都在同一实体上完成，待归属时 booked 为空。
    fn book_fill(
        &mut self,
        row: &TradeRow,
        delivered: bool,
        unit: Option<f64>,
    ) -> Option<Shared<Trade>> {
        let entity = self
            .trades
            .entry(row.0.clone())
            .or_insert_with(|| Shared::new(Trade::from_row(row)));
        let mut t = entity.write();
        if t.info.exchange_order_id.is_empty() {
            t.info
                .exchange_order_id
                .clone_from(&row.2.exchange_order_id);
        }
        if t.info.realized_pnl.is_none() && row.2.realized_pnl.is_some() {
            t.info.realized_pnl = row.2.realized_pnl;
            self.changed_trades.insert(row.0.clone(), entity.clone());
        }
        if t.booked.is_some() {
            // 外部开仓可能早于持仓快照。核对后只补乘数，不再入账。
            if t.unit.is_none() && unit.is_some() {
                t.unit = unit;
                self.changed_trades.insert(row.0.clone(), entity.clone());
            }
            return None;
        }
        t.fields.0.clone_from(&row.1 .0);
        t.unit = unit;
        t.booked = Some(self.booked_count);
        self.booked_count += 1;
        t.delivered = delivered;
        self.changed_trades.insert(row.0.clone(), entity.clone());
        Some(entity.clone())
    }

    fn record(
        &mut self,
        key: &OrderKey,
        row: &TradeRow,
        unit: Option<f64>,
    ) -> Result<&mut LiveLedger, bool> {
        let id = &row.0;
        let Some(t) = self.book_fill(row, true, unit) else {
            let mut old = self.trades[id].write();
            return Err(!std::mem::replace(&mut old.delivered, true));
        };
        self.revision += 1;
        let entity = self.entity(key);
        let mut order = entity.write();
        let before = order.frozen();
        order.attach(id.clone(), t);
        let obs = &order.observation;
        let traded = order.traded();
        if obs.volume > 0.
            && obs
                .state
                .validate(obs.volume, traded, order.replaced)
                .is_err()
        {
            self.invalid = true;
        }
        let Some(live) = &mut self.live else {
            return Err(true);
        };
        let fill = obs.state.view(obs.volume, traded);
        let after = if order.freezes() { fill.remaining } else { 0. };
        let change = after - before;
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
        let unit = unit
            .or_else(|| self.orders.get(&key)?.read().unit)
            .or_else(|| {
                let live = self.live.as_ref()?;
                live.indices(&key.0)
                    .iter()
                    .find_map(|&i| live.book().legs[i].data.unit)
            });
        let live = match self.record(&key, row, unit) {
            Ok(live) => live,
            Err(deliver) => return deliver,
        };
        let (qty, price) = (row.1 .2, row.1 .3);
        let Some((sign, offset)) = side else {
            // @trace 成交的方向或开平信息不足，需核对持仓
            trace!(qty, price);
            self.invalid = true;
            return true;
        };
        // 外部首次开仓先记数量供柜台核对，乘数不明时禁止继续交易和估值。
        if !live.apply(&key.0, sign, qty, price, offset, unit) {
            // @trace 无法将成交计入当前持仓
            trace!(qty, price, sign, unit);
            self.invalid = true;
        } else if unit.is_none_or(|v| !v.is_finite() || v <= 0.) {
            // @trace 已记录成交数量，合约乘数缺失或无效，需核对持仓
            trace!(qty, price, unit);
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
        let unit = Some(1.);
        let change = if buy { row.1 .2 } else { -row.1 .2 };
        let price = row.1 .3;
        let live = match self.record(&key, row, unit) {
            Ok(live) => live,
            Err(deliver) => return deliver,
        };
        if time <= 0 || !live.wallet_fill((key.0, side), &key.1, time, change, price, asset) {
            self.invalid = true;
        }
        true
    }

    pub fn missing_orders(&self) -> Vec<&OrderKey> {
        self.orders
            .iter()
            .filter(|(_, o)| o.read().gap() == Some(Gap::Trades))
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
        same_revision: bool,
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
            // 同步撮合以同一修订的持仓校准。未决委托、未入账成交或持仓差异均不能放行。
            None if same_revision => {
                self.unbound.is_empty()
                    && self.trades.len() == self.booked_count
                    && self.orders.values().all(|entity| {
                        let o = entity.read();
                        o.terminal() && o.aligned()
                    })
                    && self.confirm_positions(&book, HashMap::new())
            }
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
        if o.terminal() || (o.observation.direction == crate::activity::BUY) != buy {
            0.
        } else {
            o.remaining()
        }
    }
}
