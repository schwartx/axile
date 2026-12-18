//! 以已核对的柜台快照为基准，逐笔记账。成交与估值分离，只有读者调用 mark。
use crate::{equity, AccountLedger, Holding, Leg, Mark, Offset};
use std::collections::HashMap;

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
pub(crate) struct Cached {
    pub(crate) mark: Option<Mark>,
    changed: bool,
}

pub struct LiveLedger {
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
    markets: HashMap<String, Market>,
}

impl LiveLedger {
    pub fn new(book: AccountLedger, available: f64, traded: Option<f64>) -> Self {
        Self {
            cash: (book.balance, available),
            by_symbol: Self::index(&book),
            book,
            wallet: Default::default(),
            frozen: Vec::new(),
            traded,
            projected: false,
            cache: Vec::new(),
            markets: HashMap::new(),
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
        self.cache.clear();
        self.markets.clear();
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

    pub(crate) fn indexed_symbols(&self) -> impl Iterator<Item = &str> {
        self.by_symbol.keys().map(String::as_str)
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
        let applied = self.book.apply(symbol, sign, qty, price, offset, unit);
        if self.book.legs.len() != len {
            self.index_last();
        }
        if !applied {
            return false;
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

    pub fn update(&mut self, symbol: &str, market: Market) {
        let different = self.markets.get(symbol) != Some(&market);
        if different {
            self.markets.insert(symbol.into(), market);
            self.dirty(symbol, true);
        }
    }
    pub(crate) fn dirty(&mut self, symbol: &str, reprice: bool) {
        if let Some(indices) = self.by_symbol.get(symbol) {
            for &i in indices {
                if let Some(row) = self.cache.get_mut(i) {
                    if reprice {
                        row.mark = None;
                    }
                    row.changed = true;
                }
            }
        }
    }
    pub fn mark<'a>(
        &'a mut self,
        emit: impl FnMut(usize, &'a Leg<Holding>, Mark),
    ) -> (Option<f64>, bool, bool) {
        self.mark_with(
            false,
            |s, markets| markets.get(s).copied().unwrap_or_default(),
            emit,
        )
    }
    pub(crate) fn mark_with<'a>(
        &'a mut self,
        complete: bool,
        market: impl Fn(&str, &HashMap<String, Market>) -> Market,
        mut emit: impl FnMut(usize, &'a Leg<Holding>, Mark),
    ) -> (Option<f64>, bool, bool) {
        self.prepare();
        let mut total = self.wallet.unsettled.values().copied().sum::<Option<f64>>();
        let mut expired = false;
        let mut projected = self.projected || !self.frozen.is_empty();
        for (index, (leg, row)) in self.book.legs.iter().zip(&mut self.cache).enumerate() {
            let changed = complete || row.changed || row.mark.is_none();
            let mark = *row.mark.get_or_insert_with(|| {
                let m = market(&leg.symbol, &self.markets);
                let mut quote = leg.data.quote(m.price, m.unit, m.closed, m.valid);
                if let Some(asset) = &leg.data.wallet_asset {
                    quote.wallet_rate = Some(self.wallet.rates.contribution(asset));
                }
                leg.mark(quote)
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
