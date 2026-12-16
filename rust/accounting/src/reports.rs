//! 同一交易会话内，委托只提供累计量和冻结变化，唯一逐笔才改变持仓。
use crate::{AccountLedger, LiveLedger, Offset};
use std::collections::{HashMap, HashSet};

type TradeKey = (String, String, String);
type OrderKey = (String, String);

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
    // 首份柜台持仓已包含但尚未收到明细的成交。
    covered: f64,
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
            (self.volume - self.filled.max(self.traded + self.covered)).max(0.)
        } else {
            0.
        }
    }

    fn aligned(&self) -> bool {
        self.status != Status::Pending && self.filled == self.traded + self.covered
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
    trades: HashSet<TradeKey>,
    pub execution: Option<String>,
    pub invalid: bool,
    absolute: bool,
    pub revision: u64,
}

impl Account {
    pub fn invalidate(&mut self) {
        self.invalid = true;
        self.revision += 1;
    }

    pub fn end_execution(&mut self) {
        self.execution = None;
    }

    pub fn settled(&self, symbol: Option<&str>) -> bool {
        self.absolute
            || self.orders.iter().all(|((name, _), o)| {
                symbol.is_some_and(|s| s != name)
                    || o.aligned()
                    || (!o.submitted && self.live.is_none())
            })
    }

    pub fn order_ready(&self, key: &OrderKey) -> bool {
        !self.invalid
            && self.execution.is_some()
            && self
                .orders
                .get(key)
                .is_some_and(|o| o.submitted && o.terminal() && o.aligned())
    }

    pub fn replacement(&self, key: &OrderKey) -> Option<(f64, f64)> {
        if self.invalid || self.execution.is_none() {
            return None;
        }
        self.orders.get(key)?.replacement()
    }

    /// 在原生发送的临界区内登记新单并占用原单的剩余量，拆单共享同一额度。
    pub fn submit(&mut self, key: OrderKey, volume: f64, parent: Option<(String, f64)>) -> bool {
        if (self.execution.is_some()
            && (self.invalid
                || self
                    .orders
                    .iter()
                    .any(|((symbol, _), o)| symbol == &key.0 && o.terminal() && !o.aligned())))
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
        // 登录后的历史委托可能晚于账户页的首份持仓，不能把历史成交当作本轮缺报。
        let order = self.orders.entry(key.clone()).or_insert_with(|| Order {
            covered: if queried && self.execution.is_none() {
                filled
            } else {
                0.
            },
            ..Order::default()
        });
        if filled < order.filled {
            return false;
        }
        if order.terminal() && status == Status::Active {
            // 迟到的活跃委托不能复活旧单；若累计反而更高，原终态已不可信。
            self.invalid |= filled > order.filled;
            return false;
        }
        if (order.status == status || order.terminal())
            && order.filled == filled
            && order.volume == volume
        {
            return order.status == status;
        }
        let before = order.frozen();
        let side = order.close.or(close);
        if self.execution.is_some() && !order.submitted {
            self.invalid = true;
        }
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
        let change = order.frozen() - before;
        if let (Some(live), Some(sign)) = (&mut self.live, side) {
            if change != 0. {
                live.freeze(&key.0, sign, change);
            }
        }
        true
    }

    /// SDK 提供整份绝对持仓时直接采用，不从逐笔重复推算。
    pub fn sync_absolute(&mut self, book: AccountLedger, available: f64) {
        self.absolute = true;
        self.rebase(book, available, None);
        self.invalid = false;
        self.revision += 1;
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

    /// 返回是否首次收到该笔成交。即使账本失效，原始成交仍须交给上层审计。
    pub fn trade(
        &mut self,
        key: OrderKey,
        identity: (String, String),
        fill: (f64, f64),
        side: Option<(i8, Offset)>,
        unit: Option<f64>,
    ) -> bool {
        if !self.trades.insert((key.0.clone(), identity.0, identity.1)) {
            return false;
        }
        self.revision += 1;
        let (qty, price) = fill;
        if !qty.is_finite() || qty <= 0. {
            self.invalid = true;
            return true;
        }
        let order = self.orders.entry(key.clone()).or_default();
        let before = order.frozen();
        order.traded += qty;
        if order.covered > 0. {
            if qty > order.covered {
                self.invalid = true;
            }
            order.covered = (order.covered - qty).max(0.);
            return true;
        }
        let Some(live) = &mut self.live else {
            return true;
        };
        if self.execution.is_some()
            && (!order.submitted || order.traded + order.replaced > order.volume)
        {
            self.invalid = true;
        }
        let Some((sign, offset)) = side else {
            self.invalid = true;
            return true;
        };
        let change = order.frozen() - before;
        if let Some(close) = order.close {
            if change != 0. {
                live.freeze(&key.0, close, change);
            }
        }
        if !price.is_finite()
            || price <= 0.
            || unit.is_some_and(|v| !v.is_finite() || v <= 0.)
            || (self.execution.is_some() && unit.is_none())
            || !live.apply(&key.0, sign, qty, price, offset, unit)
        {
            self.invalid = true;
        }
        true
    }

    pub fn missing(&self) -> f64 {
        self.orders
            .values()
            .map(|o| (o.filled - o.traded - o.covered).max(0.))
            .sum()
    }

    /// 首次建账覆盖此前的回报。后续执行只能以与本地逐笔对齐的柜台持仓重新定基。
    pub fn sync(
        &mut self,
        book: AccountLedger,
        available: f64,
        traded: Option<f64>,
        execution: Option<String>,
    ) -> bool {
        if self.execution.is_some() || !book.balance.is_finite() || !available.is_finite() {
            return false;
        }
        if let Some(live) = &self.live {
            if execution.is_some() && !live.matches_positions(&book, traded) {
                return false;
            }
        } else {
            for order in self.orders.values_mut() {
                order.covered = (order.filled - order.traded).max(0.);
            }
        }
        if execution.is_some() && self.orders.values().any(|o| !o.terminal() || !o.aligned()) {
            return false;
        }
        self.revision += 1;
        let missing = self.missing();
        if let Some(live) = &mut self.live {
            if execution.is_none() && !self.invalid {
                live.observe(book, available, traded, missing);
                return true;
            }
        }
        self.rebase(book, available, traded);
        for order in self.orders.values_mut() {
            order.submitted = false;
        }
        self.execution = execution;
        self.invalid = false;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // 撤单后重报价和分批发送共用一个余额；迟到的累计修正不能沿用旧报价时的额度。
    #[test]
    fn replacement_reserves_the_confirmed_remainder_once() {
        let mut account = Account::default();
        account.sync(
            AccountLedger::new(1000., vec![]),
            900.,
            None,
            Some("r".into()),
        );
        let old = ("A".into(), "old".into());
        account.submit(old.clone(), 10., None);
        account.order(old.clone(), 10., 0., Status::Canceled, None, false);
        let parent = Some(("old".into(), 0.));
        assert!(account.submit(("A".into(), "one".into()), 2., parent.clone()));
        assert!(!account.submit(("A".into(), "two".into()), 9., parent.clone()));
        account.order(old.clone(), 10., 6., Status::Canceled, None, false);
        account.trade(
            old.clone(),
            ("EX".into(), "u".into()),
            (6., 100.),
            Some((1, Offset::Open { today: true })),
            Some(10.),
        );
        assert_eq!(account.replacement(&old), Some((6., 2.)));
        assert!(!account.submit(("A".into(), "three".into()), 1., parent));
    }
}
