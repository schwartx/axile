//! 以已核对的柜台快照为基准，逐笔记账。成交与估值分离，只有读者调用 mark。
use crate::{equity, AccountLedger, Holding, Leg, Mark, Offset};

#[derive(Clone, Copy, PartialEq)]
pub struct Market {
    pub price: Option<f64>,
    pub unit: Option<f64>,
    pub closed: bool,
    pub valid: bool,
}

impl Default for Market {
    fn default() -> Self {
        Self {
            price: None,
            unit: None,
            closed: false,
            valid: true,
        }
    }
}

#[derive(Default)]
struct Cached {
    market: Market,
    mark: Option<Mark>,
    changed: bool,
}

struct Pending {
    available: f64,
    book: AccountLedger,
    traded: Option<f64>,
    missing: f64,
}

pub struct LiveLedger {
    pub cash: (f64, f64),
    book: AccountLedger,
    // 平仓委托可能先于建仓明细到达。
    frozen: Vec<(String, i8, f64)>,
    traded: Option<f64>,
    pending: Option<Box<Pending>>,
    pub reconciling: bool,
    projected: bool,
    // 按持仓顺序保存。换基准前即使清仓也保留对应的已实现价差。
    cache: Vec<Cached>,
}

impl LiveLedger {
    pub fn new(book: AccountLedger, available: f64, traded: Option<f64>) -> Self {
        Self {
            cash: (book.balance, available),
            book,
            frozen: Vec::new(),
            traded,
            pending: None,
            reconciling: false,
            projected: false,
            cache: Vec::new(),
        }
    }

    /// 复用账户会话，换基准时清除旧持仓顺序对应的估值和冻结增量。
    pub(crate) fn rebase(&mut self, book: AccountLedger, available: f64, traded: Option<f64>) {
        self.cash = (book.balance, available);
        self.book = book;
        self.traded = traded;
        self.pending = None;
        self.reconciling = false;
        self.projected = false;
        self.frozen.clear();
        self.cache.clear();
    }

    /// 钱包推送只包含变化方向的绝对数量，单向模式按合约整体替换。
    pub fn update_wallet(
        &mut self,
        balance: f64,
        changes: Vec<(String, Option<bool>, f64, f64, f64)>,
    ) {
        self.book.balance = balance;
        self.cache.clear();
        for (symbol, side, amount, entry, rate) in changes {
            let sign = if side.unwrap_or(amount > 0.) { 1 } else { -1 };
            let index = self
                .book
                .legs
                .iter()
                .position(|leg| leg.symbol == symbol && (side.is_none() || leg.sign == sign));
            if amount == 0. {
                if let Some(i) = index {
                    self.book.legs.swap_remove(i);
                }
                continue;
            }
            let leg = Leg {
                symbol,
                sign,
                position: crate::Position::from_average(amount.abs(), 0., entry, None),
                data: Holding {
                    unit: Some(1.),
                    wallet_rate: Some(rate),
                    ..Holding::default()
                },
            };
            if let Some(i) = index {
                self.book.legs[i] = leg;
            } else {
                self.book.legs.push(leg);
            }
        }
    }

    pub fn book(&self) -> &AccountLedger {
        &self.book
    }

    /// 执行重新采用柜台成本和行情，只比较可由逐笔确定的数量及今昨分桶。
    pub fn matches_positions(&self, book: &AccountLedger, traded: Option<f64>) -> bool {
        !self.traded.zip(traded).is_some_and(|(old, new)| old != new)
            && self
                .book
                .legs
                .iter()
                .filter(|l| l.position.qty > 0.)
                .count()
                == book.legs.len()
            && book.legs.iter().all(|next| {
                self.book.legs.iter().any(|old| {
                    old.symbol == next.symbol
                        && old.sign == next.sign
                        && old.position.qty == next.position.qty
                        && old.position.today == next.position.today
                })
            })
    }

    pub fn waiting(&self) -> bool {
        self.pending.is_some()
    }

    /// 累计开平量识别净持仓相同的旧快照。无累计量时使用已报未收到明细的手数。
    pub fn observe(
        &mut self,
        book: AccountLedger,
        available: f64,
        traded: Option<f64>,
        missing: f64,
    ) {
        self.pending = None;
        self.reconciling = true;
        let missing = traded
            .zip(self.traded)
            .map_or(missing, |(new, old)| new - old);
        if missing > 0. {
            self.pending = Some(Box::new(Pending {
                available,
                book,
                traded,
                missing,
            }));
        } else if missing == 0. && self.book.matches(&book) {
            self.rebase(book, available, traded);
        }
    }

    pub fn freeze(&mut self, symbol: &str, sign: i8, change: f64) {
        if let Some(index) = self.book.freeze(symbol, sign, change) {
            if let Some(row) = self.cache.get_mut(index) {
                row.changed = true;
            }
        } else if let Some(i) = self.pending_freeze(symbol, sign) {
            self.frozen[i].2 += change;
            if self.frozen[i].2 == 0. {
                self.frozen.swap_remove(i);
            }
        } else {
            self.frozen.push((symbol.to_owned(), sign, change));
        }
    }

    fn pending_freeze(&self, symbol: &str, sign: i8) -> Option<usize> {
        self.frozen
            .iter()
            .position(|(s, d, _)| s == symbol && *d == sign)
    }

    pub fn apply(
        &mut self,
        symbol: &str,
        sign: i8,
        qty: f64,
        price: f64,
        offset: Offset,
        unit: Option<f64>,
    ) -> bool {
        if !self.book.apply(symbol, sign, qty, price, offset, unit) {
            return false;
        }
        if let Some(i) = self.pending_freeze(symbol, sign) {
            let (_, _, change) = self.frozen.swap_remove(i);
            self.freeze(symbol, sign, change);
        }
        // 新开反向仓继承另一方向已经收到的行情。
        if !self.cache.is_empty() && self.cache.len() < self.book.legs.len() {
            let market = self
                .book
                .legs
                .iter()
                .zip(&self.cache)
                .find(|(leg, _)| leg.symbol == symbol)
                .map(|(_, row)| row.market)
                .unwrap_or_default();
            self.cache.push(Cached {
                market,
                ..Cached::default()
            });
        }
        for (leg, row) in self.book.legs.iter().zip(&mut self.cache) {
            if leg.symbol == symbol && (leg.sign == sign || unit.is_some()) {
                row.mark = None;
            }
        }
        self.projected = true;
        if let Some(total) = &mut self.traded {
            *total += qty;
        }
        if let Some(p) = self.pending.as_mut() {
            p.missing -= qty;
            if p.missing <= 0. {
                let p = self.pending.take().unwrap();
                self.observe(p.book, p.available, p.traded, p.missing);
            }
        }
        true
    }

    fn prepare(&mut self) {
        if self.cache.is_empty() {
            self.cache = (0..self.book.legs.len())
                .map(|_| Cached::default())
                .collect();
        }
    }

    pub fn update(&mut self, symbol: &str, market: Market) {
        self.prepare();
        for (leg, row) in self.book.legs.iter().zip(&mut self.cache) {
            if leg.symbol == symbol {
                if row.market != market {
                    row.market = market;
                    row.mark = None;
                }
                // 价格相同也可能需要展示新的行情时间。
                row.changed = true;
            }
        }
    }

    /// 只重算成交或行情变化的持仓。仍按快照顺序汇总，避免反复加减浮点价差产生漂移。
    pub fn mark<'a>(
        &'a mut self,
        mut emit: impl FnMut(usize, &'a Leg<Holding>, Mark),
    ) -> (Option<f64>, bool, bool) {
        self.prepare();
        let mut total = Some(0.);
        let mut expired = false;
        let mut projected = self.projected || self.reconciling || !self.frozen.is_empty();
        for (index, (leg, row)) in self.book.legs.iter().zip(&mut self.cache).enumerate() {
            let changed = row.changed || row.mark.is_none();
            let mark = *row.mark.get_or_insert_with(|| {
                let m = row.market;
                leg.mark(leg.data.quote(m.price, m.unit, m.closed, m.valid))
            });
            expired |= !mark.valid;
            projected |= leg.data.frozen_change != 0.;
            total = total.zip(mark.change).map(|(a, b)| a + b);
            if changed {
                emit(index, leg, mark);
                row.changed = false;
            }
        }
        (
            total.and_then(|n| equity(self.book.balance, n)),
            expired,
            projected,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // 价格未变的平仓也必须撤下旧行，已实现价差不能随行消失或在下一次更新重复计入。
    #[test]
    fn close_at_unchanged_quotes_replaces_only_the_closed_leg() {
        let mut ledger = LiveLedger::new(AccountLedger::new(1000., vec![]), 1000., Some(0.));
        let open = Offset::Open { today: true };
        ledger.apply("A", 1, 1., 100., open, Some(10.));
        ledger.apply("B", -1, 2., 100., open, Some(10.));
        let quote = Market {
            price: Some(101.),
            ..Market::default()
        };
        ledger.update("A", quote);
        ledger.update("B", quote);
        assert_eq!(ledger.mark(|_, _, _| {}).0, Some(990.));
        let close = Offset::Close { today: 1. };
        ledger.apply("A", 1, 1., 103., close, None);
        let mut rows = Vec::new();
        let after = ledger.mark(|i, leg, _| rows.push((i, leg.position.qty)));
        assert_eq!(after.0, Some(1010.));
        assert_eq!(after, ledger.mark(|_, _, _| panic!("unchanged leg")));
        assert_eq!(rows, [(0, 0.)]);
    }
}
