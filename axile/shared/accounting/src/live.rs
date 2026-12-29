//! 以已核对的柜台快照为基准，逐笔记账。成交与估值分离，只有读者调用 mark。
use crate::{equity, AccountLedger, Holding, Leg, Mark, Offset};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};

// 只在持仓布局改变时分配新代次。即使整个 LiveLedger 被替换也不能复用旧行号。
fn layout_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

#[derive(Default, Clone, Copy)]
pub struct MarkCursor {
    layout: u64,
    version: u64,
    visible: usize,
}

impl MarkCursor {
    pub fn visible(self) -> usize {
        self.visible
    }

    pub fn continues(self, previous: Self) -> bool {
        self.layout != 0 && self.layout == previous.layout
    }
}

#[derive(Clone, Copy, PartialEq)]
pub struct Market {
    pub price: Option<f64>,
    pub unit: Option<f64>,
    pub closed: bool,
    pub valid: bool,
    pub reference: Option<&'static str>,
}

impl Default for Market {
    fn default() -> Self {
        Self {
            price: None,
            unit: None,
            closed: false,
            valid: true,
            reference: None,
        }
    }
}

#[derive(Default)]
pub(crate) struct Cached {
    pub(crate) mark: Option<Mark>,
    changed: bool,
    version: u64,
}

pub struct LiveLedger {
    pub(crate) layout: u64,
    version: u64,
    pub cash: (f64, f64),
    pub(crate) book: AccountLedger,
    by_symbol: HashMap<String, Vec<usize>>,
    pub(crate) wallet: crate::wallet::Wallet,
    // 平仓委托可能先于建仓明细到达。
    frozen: Vec<(String, i8, f64)>,
    pub(crate) traded: Option<f64>,
    pub(crate) projected: bool,
    // 按持仓顺序保存。换基准前即使清仓也保留对应的已实现价差。
    pub(crate) cache: Vec<Cached>,
}

impl LiveLedger {
    pub fn new(book: AccountLedger, available: f64, traded: Option<f64>) -> Self {
        Self {
            layout: layout_id(),
            version: 0,
            cash: (book.balance, available),
            by_symbol: Self::index(&book),
            book,
            wallet: Default::default(),
            frozen: Vec::new(),
            traded,
            projected: false,
            cache: Vec::new(),
        }
    }

    /// 复用账户会话，换基准时清除旧持仓顺序对应的估值和冻结增量。
    pub(crate) fn rebase(&mut self, book: AccountLedger, available: f64, traded: Option<f64>) {
        self.cash = (book.balance, available);
        self.by_symbol = Self::index(&book);
        self.book = book;
        self.traded = traded;
        self.projected = false;
        self.frozen.clear();
        self.reset_marks();
    }

    pub(crate) fn reset_marks(&mut self) {
        self.cache.clear();
        self.layout = layout_id();
    }

    pub(crate) fn quote_changed(&mut self, symbol: &str, reprice: bool) {
        if let Some(indices) = self.by_symbol.get(symbol) {
            for &i in indices {
                if let Some(row) = self.cache.get_mut(i) {
                    row.changed = true;
                    if reprice {
                        row.mark = None;
                    }
                }
            }
        }
    }

    pub fn book(&self) -> &AccountLedger {
        &self.book
    }

    fn index(book: &AccountLedger) -> HashMap<String, Vec<usize>> {
        let mut index = HashMap::<String, Vec<usize>>::new();
        for (i, leg) in book.legs.iter().enumerate() {
            index.entry(leg.symbol.clone()).or_default().push(i);
        }
        index
    }

    pub(crate) fn indices(&self, symbol: &str) -> &[usize] {
        self.by_symbol.get(symbol).map_or(&[], Vec::as_slice)
    }

    pub(crate) fn index_last(&mut self) {
        let i = self.book.legs.len() - 1;
        self.by_symbol
            .entry(self.book.legs[i].symbol.clone())
            .or_default()
            .push(i);
    }

    pub(crate) fn remove_leg(&mut self, i: usize) {
        let removed = self.book.legs.swap_remove(i);
        let indices = self.by_symbol.get_mut(&removed.symbol).unwrap();
        indices.retain(|&j| j != i);
        if indices.is_empty() {
            self.by_symbol.remove(&removed.symbol);
        }
        // swap_remove 将末尾持仓移到 i，同品种的下标仍按账本顺序排列。
        if let Some(moved) = self.book.legs.get(i) {
            let indices = self.by_symbol.get_mut(&moved.symbol).unwrap();
            *indices.last_mut().unwrap() = i;
            indices.sort_unstable();
        }
    }

    fn side_index(&self, symbol: &str, sign: i8) -> Option<usize> {
        self.indices(symbol)
            .iter()
            .copied()
            .find(|&i| self.book.legs[i].sign == sign)
    }

    pub(crate) fn frozen(&self, symbol: &str, sign: i8) -> f64 {
        self.side_index(symbol, sign)
            .map_or(0., |i| self.book.legs[i].data.frozen_volume())
    }

    pub fn freeze(&mut self, symbol: &str, sign: i8, change: f64) {
        if let Some(index) = self.side_index(symbol, sign) {
            self.book.legs[index].data.frozen_change += change;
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

    pub(crate) fn attach_freeze(&mut self, symbol: &str, sign: i8) {
        if let Some(i) = self.pending_freeze(symbol, sign) {
            let (_, _, change) = self.frozen.swap_remove(i);
            self.freeze(symbol, sign, change);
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
        let len = self.book.legs.len();
        let shown = self
            .side_index(symbol, sign)
            .is_some_and(|i| self.book.legs[i].position.qty > 0.);
        let applied = self.book.apply(symbol, sign, qty, price, offset, unit);
        if self.book.legs.len() != len {
            self.index_last();
        }
        if !applied {
            return false;
        }
        if shown
            != self
                .side_index(symbol, sign)
                .is_some_and(|i| self.book.legs[i].position.qty > 0.)
        {
            self.reset_marks();
        }
        self.attach_freeze(symbol, sign);
        // 新开反向仓继承另一方向已经收到的行情。
        if !self.cache.is_empty() && self.cache.len() < self.book.legs.len() {
            self.cache.push(Cached::default());
        }
        for &i in &self.by_symbol[symbol] {
            if self.book.legs[i].sign == sign || unit.is_some() {
                if let Some(row) = self.cache.get_mut(i) {
                    row.mark = None;
                }
            }
        }
        self.projected = true;
        if let Some(total) = &mut self.traded {
            *total += qty;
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

    pub(crate) fn mark_with<'a>(
        &'a mut self,
        cursor: &mut MarkCursor,
        market: impl Fn(&str) -> Market,
        mut emit: impl FnMut(usize, &'a Leg<Holding>, Mark),
    ) -> (Option<f64>, bool, bool) {
        self.prepare();
        self.version += 1;
        let previous = *cursor;
        *cursor = MarkCursor {
            layout: self.layout,
            version: self.version,
            visible: 0,
        };
        let complete = !cursor.continues(previous);

        let mut total = self.wallet.unsettled.values().copied().sum::<Option<f64>>();
        let mut expired = false;
        let mut projected = self.projected || !self.frozen.is_empty();
        for (leg, row) in self.book.legs.iter().zip(&mut self.cache) {
            if row.changed || row.mark.is_none() {
                row.version = self.version;
                row.changed = false;
            }
            let mark = *row.mark.get_or_insert_with(|| {
                let m = market(&leg.symbol);
                let mut quote = leg.data.quote(m.price, m.unit, m.closed, m.valid);
                if let Some(asset) = &leg.data.wallet_asset {
                    quote.wallet_rate = Some(self.wallet.rates.contribution(asset));
                }
                let mut mark = leg.mark(quote);
                // 休市参考价只解释货值，不能重复计入柜台已结算的盈亏。
                if m.reference.is_some() && mark.closed && leg.position.qty > 0. {
                    mark.change = mark.value.map(|_| 0.);
                    mark.daily = leg.data.profit;
                }
                mark
            });
            expired |= !mark.valid;
            projected |= leg.data.frozen_change != 0.;
            total = total.zip(mark.change).map(|(a, b)| a + b);
            // 清仓腿仍参与已实现盈亏求和，但不占用展示行号。
            if leg.position.qty > 0. {
                if complete || row.version > previous.version {
                    emit(cursor.visible, leg, mark);
                }
                cursor.visible += 1;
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

    #[test]
    fn closed_reference_changes_notional_only() {
        let mut ledger = LiveLedger::new(AccountLedger::new(1000., vec![]), 1000., Some(0.));
        ledger.apply("A", 1, 1., 100., Offset::Open { today: true }, Some(10.));
        let mut cursor = MarkCursor::default();
        let reference = Market {
            price: Some(101.),
            closed: true,
            reference: Some("ctp_day_close"),
            ..Market::default()
        };
        let result = ledger.mark_with(
            &mut cursor,
            |_| reference,
            |_, _, mark| {
                assert_eq!(mark.value, Some(1010.));
            },
        );
        assert_eq!(result.0, Some(1000.));
        ledger.quote_changed("A", true);
        let open = Market {
            price: Some(101.),
            ..Market::default()
        };
        assert_eq!(
            ledger.mark_with(&mut cursor, |_| open, |_, _, _| {}).0,
            Some(1010.)
        );
    }

    // 价格未变的平仓也必须撤下旧行，已实现价差不能随行消失或在下一次更新重复计入。
    #[test]
    fn close_resets_visible_indices_and_keeps_realized_pnl() {
        let mut ledger = LiveLedger::new(AccountLedger::new(1000., vec![]), 1000., Some(0.));
        let mut cursor = MarkCursor::default();
        let open = Offset::Open { today: true };
        ledger.apply("A", 1, 1., 100., open, Some(10.));
        ledger.apply("B", -1, 2., 100., open, Some(10.));
        let quote = Market {
            price: Some(101.),
            ..Market::default()
        };
        assert_eq!(
            ledger.mark_with(&mut cursor, |_| quote, |_, _, _| {}).0,
            Some(990.)
        );
        let close = Offset::Close { today: 1. };
        ledger.apply("A", 1, 1., 103., close, None);
        let mut rows = Vec::new();
        let after = ledger.mark_with(
            &mut cursor,
            |_| quote,
            |i, leg, _| rows.push((i, leg.position.qty)),
        );
        assert_eq!(after.0, Some(1010.));
        assert_eq!(
            after,
            ledger.mark_with(&mut cursor, |_| quote, |_, _, _| panic!("unchanged leg"))
        );
        assert_eq!(rows, [(0, 2.)]);
    }
}
