//! 每个账户连接共享一份不可变行情。盘口、成交和标记价有各自的观测时间。
use super::price::PyPrice;
use pyo3::{exceptions::PyKeyError, prelude::*};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

pub(super) const MARK_MAX_AGE_MS: u64 = 3500;

#[derive(Default)]
pub(super) struct Entry {
    pub(super) book: Option<Py<PyPrice>>,
    pub(super) last: Option<Py<PyPrice>>,
    pub(super) mark: Option<(f64, i64)>,
}

impl Entry {
    fn update(
        &mut self,
        py: Python<'_>,
        quote: Py<PyPrice>,
        book: bool,
        last: bool,
    ) -> PyResult<()> {
        let q = quote.get();
        let current = |old: &Option<Py<PyPrice>>| {
            old.as_ref()
                .is_none_or(|p| q.timestamp >= p.get().timestamp)
        };
        if last && q.row.1.is_finite() && q.row.1 > 0. && current(&self.last) {
            self.last = Some(quote.clone_ref(py));
        }
        if book && current(&self.book) {
            self.book = Some(quote);
            if self.mark.is_some() {
                self.merge_mark(py)?;
            }
        }
        Ok(())
    }

    fn merge_mark(&mut self, py: Python<'_>) -> PyResult<()> {
        if let Some(book) = &mut self.book {
            let mut q = book.get().clone();
            q.mark_price = self.mark.map(|m| m.0);
            *book = Py::new(py, q)?;
        }
        Ok(())
    }
}

#[derive(Clone, Default)]
#[pyclass(
    frozen,
    from_py_object,
    name = "AccountQuotes",
    module = "axile.shared._native._trading"
)]
pub(super) struct Quotes(Arc<Mutex<HashMap<String, Entry>>>);

impl Quotes {
    pub(super) fn read(&self) -> std::sync::MutexGuard<'_, HashMap<String, Entry>> {
        self.0.lock().unwrap()
    }
}

#[pymethods]
impl Quotes {
    #[new]
    fn new() -> Self {
        Self::default()
    }
    // CTP 严格拒绝同时间戳的推送，快照和其他柜台允许同一时刻更新。
    fn update_ctp(&self, py: Python<'_>, quote: Py<PyPrice>, keep_book: bool) -> (bool, bool, bool) {
        let q = quote.get();
        let limit = (q.received_at + super::watch::estimate::QUOTE_FUTURE_TOLERANCE_SECONDS) * 1000.;
        let newer = |old: &Option<Py<PyPrice>>| {
            old.as_ref().is_none_or(|p| q.timestamp > p.get().timestamp || p.get().timestamp as f64 > limit)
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
            row.last = Some(quote.clone_ref(py));
        }
        if !keep_book {
            row.book = Some(quote);
        }
        (!keep_book, last, false)
    }
    #[pyo3(signature=(quote, *, book=true, last=true))]
    fn update(
        &self,
        py: Python<'_>,
        quote: Py<PyPrice>,
        book: bool,
        last: bool,
    ) -> PyResult<()> {
        self.read()
            .entry(quote.get().row.0.clone())
            .or_default()
            .update(py, quote, book, last)
    }
    /// 返回写入后的盘口，过期快照沿用已有的新报价。
    fn merge_snapshot(&self, py: Python<'_>, quote: Py<PyPrice>) -> PyResult<Py<PyPrice>> {
        let mut rows = self.read();
        let row = rows.entry(quote.get().row.0.clone()).or_default();
        row.update(py, quote, true, true)?;
        Ok(row.book.as_ref().unwrap().clone_ref(py))
    }
    pub(super) fn get(&self, py: Python<'_>, symbol: &str) -> Option<Py<PyPrice>> {
        self.read()
            .get(symbol)?
            .book
            .as_ref()
            .map(|q| q.clone_ref(py))
    }
    fn last(&self, py: Python<'_>, symbol: &str) -> Option<Py<PyPrice>> {
        self.read()
            .get(symbol)?
            .last
            .as_ref()
            .map(|q| q.clone_ref(py))
    }
    fn __getitem__(&self, py: Python<'_>, symbol: &str) -> PyResult<Py<PyPrice>> {
        self.get(py, symbol)
            .ok_or_else(|| PyKeyError::new_err(symbol.to_owned()))
    }
    fn __contains__(&self, symbol: &str) -> bool {
        self.read().get(symbol).is_some_and(|r| r.book.is_some())
    }
    fn snapshot(&self, py: Python<'_>, symbols: Vec<String>) -> HashMap<String, Py<PyPrice>> {
        let rows = self.0.lock().unwrap();
        symbols
            .into_iter()
            .filter_map(|s| rows.get(&s)?.book.as_ref().map(|q| (s, q.clone_ref(py))))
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
    fn mark(
        &self,
        py: Python<'_>,
        symbol: String,
        price: f64,
        time: i64,
        now: i64,
    ) -> PyResult<()> {
        if now.abs_diff(time) > MARK_MAX_AGE_MS {
            return Ok(());
        }
        let mut rows = self.0.lock().unwrap();
        let row = rows.entry(symbol).or_default();
        if row.mark.is_none_or(|m| time > m.1) {
            row.mark = Some((price, time));
            row.merge_mark(py)?;
        }
        Ok(())
    }
    fn clear_marks(&self, py: Python<'_>, symbol: Option<&str>) -> PyResult<()> {
        let mut rows = self.0.lock().unwrap();
        for (s, r) in rows.iter_mut() {
            if symbol.is_none_or(|k| k == s) && r.mark.take().is_some() {
                r.merge_mark(py)?;
            }
        }
        rows.retain(|_, r| r.mark.is_some() || r.book.is_some() || r.last.is_some());
        Ok(())
    }
    fn clear_books(&self) {
        self.0.lock().unwrap().retain(|_, r| {
            r.book = None;
            r.last = None;
            r.mark.is_some()
        });
    }
}
