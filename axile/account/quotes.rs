//! 同一账户连接共用行情缓存。盘口、成交和标记价有各自的观测时间。
use super::price::PriceData;
#[cfg(feature = "python")]
use pyo3::{exceptions::PyKeyError, prelude::*};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

pub(super) const MARK_MAX_AGE_MS: u64 = 3500;

#[derive(Default)]
pub(super) struct Entry {
    pub(super) book: Option<PriceData>,
    pub(super) last: Option<PriceData>,
    pub(super) mark: Option<(f64, i64)>,
}

impl Entry {
    // CTP 同一交易所时间只接收一次。其他柜台允许在同一毫秒补全盘口。
    fn update(&mut self, quote: &mut PriceData, strict: bool) -> bool {
        let ahead = |q: &PriceData| {
            q.received_at > 0.
                && q.timestamp as f64 > (q.received_at + super::price::validation::FUTURE) * 1000.
        };
        let newer = |old: &Option<PriceData>| {
            old.as_ref().is_none_or(|previous| {
                ahead(previous)
                    || quote.timestamp > previous.timestamp
                    || (!strict && quote.timestamp == previous.timestamp)
            })
        };
        if !newer(&self.book) {
            return false;
        }
        if quote.row.1.is_finite()
            && quote.row.1 > 0.
            && newer(&self.last)
            && quote.timestamp > 0
            && !ahead(quote)
        {
            self.last = Some(quote.clone());
        }
        if let Some((mark, _)) = self.mark {
            quote.mark_price = Some(mark);
        }
        self.book = Some(quote.clone());
        true
    }

    fn merge_mark(&mut self) {
        if let Some(book) = &mut self.book {
            book.mark_price = self.mark.map(|m| m.0);
        }
    }
}

#[derive(Clone, Default)]
#[cfg_attr(
    feature = "python",
    pyclass(
        frozen,
        from_py_object,
        name = "AccountQuotes",
        module = "axile.shared._native._trading"
    )
)]
pub(super) struct Quotes(Arc<Mutex<HashMap<String, Entry>>>);

impl Quotes {
    pub(super) fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Entry>> {
        self.0.lock().unwrap()
    }

    pub(super) fn apply(&self, quote: &mut PriceData, strict: bool) -> bool {
        self.lock()
            .entry(quote.row.0.clone())
            .or_default()
            .update(quote, strict)
    }

    pub(super) fn get(&self, symbol: &str) -> Option<PriceData> {
        self.lock().get(symbol)?.book.clone()
    }
    pub(super) fn last(&self, symbol: &str) -> Option<PriceData> {
        self.lock().get(symbol)?.last.clone()
    }
    pub(super) fn mark(&self, symbol: String, price: f64, time: i64, now: i64) -> bool {
        if now.abs_diff(time) > MARK_MAX_AGE_MS {
            return false;
        }
        let mut rows = self.lock();
        let row = rows.entry(symbol).or_default();
        if row.mark.is_some_and(|m| time <= m.1) {
            return false;
        }
        row.mark = Some((price, time));
        row.merge_mark();
        true
    }
    pub(super) fn clear_marks(&self, symbol: Option<&str>) {
        let mut rows = self.lock();
        for (s, r) in rows.iter_mut() {
            if symbol.is_none_or(|k| k == s) && r.mark.take().is_some() {
                r.merge_mark();
            }
        }
        rows.retain(|_, r| r.mark.is_some() || r.book.is_some() || r.last.is_some());
    }
    pub(super) fn clear_books(&self) {
        self.lock().retain(|_, r| {
            r.book = None;
            r.last = None;
            r.mark.is_some()
        });
    }
}

#[cfg(feature = "python")]
#[pymethods]
impl Quotes {
    #[new]
    fn new() -> Self {
        Self::default()
    }
    fn merge_snapshot(&self, mut quote: PriceData) -> PriceData {
        let mut rows = self.lock();
        let row = rows.entry(quote.row.0.clone()).or_default();
        row.update(&mut quote, false);
        row.book.clone().unwrap()
    }

    fn __getitem__(&self, symbol: &str) -> PyResult<PriceData> {
        self.get(symbol)
            .ok_or_else(|| PyKeyError::new_err(symbol.to_owned()))
    }
    fn __contains__(&self, symbol: &str) -> bool {
        self.lock().get(symbol).is_some_and(|r| r.book.is_some())
    }
    pub(super) fn snapshot(&self, symbols: Vec<String>) -> HashMap<String, PriceData> {
        let rows = self.lock();
        symbols
            .into_iter()
            .filter_map(|s| rows.get(&s)?.book.clone().map(|quote| (s, quote)))
            .collect()
    }
    #[pyo3(signature=(symbol=None))]
    fn clear(&self, symbol: Option<&str>) {
        let mut rows = self.lock();
        if let Some(s) = symbol {
            rows.remove(s);
        } else {
            rows.clear();
        }
    }

    fn update(&self, mut quote: PriceData) {
        self.apply(&mut quote, false);
    }
    #[pyo3(name = "get")]
    fn py_get(&self, symbol: &str) -> Option<PriceData> {
        self.get(symbol)
    }
    #[pyo3(name = "last")]
    fn py_last(&self, symbol: &str) -> Option<PriceData> {
        self.last(symbol)
    }
}
