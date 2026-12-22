//! 每个账户连接共享一份不可变行情。盘口、成交和标记价有各自的观测时间。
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
    fn update(&mut self, mut quote: PriceData, book: bool, last: bool) {
        let current =
            |old: &Option<PriceData>| old.as_ref().is_none_or(|p| quote.timestamp >= p.timestamp);
        if last && quote.row.1.is_finite() && quote.row.1 > 0. && current(&self.last) {
            self.last = Some(quote.clone());
        }
        if book && current(&self.book) {
            if let Some((mark, _)) = self.mark {
                quote.mark_price = Some(mark);
            }
            self.book = Some(quote);
        }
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
    pub(super) fn read(&self) -> std::sync::MutexGuard<'_, HashMap<String, Entry>> {
        self.0.lock().unwrap()
    }
}

impl Quotes {
    // CTP 严格拒绝同时间戳的推送，快照和其他柜台允许同一时刻更新。
    pub(super) fn update_ctp(&self, quote: &PriceData, keep_book: bool) -> (bool, bool, bool) {
        let q = quote;
        let limit =
            (q.received_at + super::watch::estimate::QUOTE_FUTURE_TOLERANCE_SECONDS) * 1000.;
        let newer = |old: &Option<PriceData>| {
            old.as_ref()
                .is_none_or(|p| q.timestamp > p.timestamp || p.timestamp as f64 > limit)
        };
        let mut rows = self.read();
        let row = rows.entry(q.row.0.clone()).or_default();
        if !newer(&row.book) {
            return (false, false, true);
        }
        let last = q.timestamp > 0
            && q.timestamp as f64 <= limit
            && q.row.1.is_finite()
            && q.row.1 > 0.
            && newer(&row.last);
        if last {
            row.last = Some(quote.clone());
        }
        if !keep_book {
            row.book = Some(quote.clone());
        }
        (!keep_book, last, false)
    }
    pub(super) fn update(&self, quote: &PriceData, book: bool, last: bool) {
        self.read()
            .entry(quote.row.0.clone())
            .or_default()
            .update(quote.clone(), book, last);
    }

    pub(super) fn get(&self, symbol: &str) -> Option<PriceData> {
        self.read().get(symbol)?.book.clone()
    }
    pub(super) fn last(&self, symbol: &str) -> Option<PriceData> {
        self.read().get(symbol)?.last.clone()
    }
    pub(super) fn mark(&self, symbol: String, price: f64, time: i64, now: i64) {
        if now.abs_diff(time) > MARK_MAX_AGE_MS {
            return;
        }
        let mut rows = self.0.lock().unwrap();
        let row = rows.entry(symbol).or_default();
        if row.mark.is_none_or(|m| time > m.1) {
            row.mark = Some((price, time));
            row.merge_mark();
        }
    }
    pub(super) fn clear_marks(&self, symbol: Option<&str>) {
        let mut rows = self.0.lock().unwrap();
        for (s, r) in rows.iter_mut() {
            if symbol.is_none_or(|k| k == s) && r.mark.take().is_some() {
                r.merge_mark();
            }
        }
        rows.retain(|_, r| r.mark.is_some() || r.book.is_some() || r.last.is_some());
    }
    pub(super) fn clear_books(&self) {
        self.0.lock().unwrap().retain(|_, r| {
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
    pub(super) fn merge_snapshot(&self, quote: &PriceData) -> PriceData {
        let mut rows = self.read();
        let row = rows.entry(quote.row.0.clone()).or_default();
        row.update(quote.clone(), true, true);
        row.book.clone().unwrap()
    }

    fn __getitem__(&self, symbol: &str) -> PyResult<PriceData> {
        self.get(symbol)
            .ok_or_else(|| PyKeyError::new_err(symbol.to_owned()))
    }
    fn __contains__(&self, symbol: &str) -> bool {
        self.read().get(symbol).is_some_and(|r| r.book.is_some())
    }
    pub(super) fn snapshot(&self, symbols: Vec<String>) -> HashMap<String, PriceData> {
        let rows = self.read();
        symbols
            .into_iter()
            .filter_map(|s| Some((s.clone(), rows.get(&s)?.book.clone()?)))
            .collect()
    }
    #[pyo3(signature=(symbol=None))]
    fn clear(&self, symbol: Option<&str>) {
        let mut rows = self.0.lock().unwrap();
        if let Some(s) = symbol {
            rows.remove(s);
        } else {
            rows.clear();
        }
    }

    #[pyo3(name="update", signature=(quote,*,book=true,last=true))]
    fn py_update(&self, quote: &PriceData, book: bool, last: bool) {
        self.update(quote, book, last)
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
