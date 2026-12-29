use super::price::PriceData;
use pyo3::{exceptions::PyKeyError, prelude::*};
use std::collections::HashMap;
#[derive(Clone, Default)]
#[pyclass(
    frozen,
    from_py_object,
    name = "AccountQuotes",
    module = "axile.shared._native._trading"
)]
pub struct Quotes(axile_core::runtime::quotes::Quotes);
impl std::ops::Deref for Quotes {
    type Target = axile_core::runtime::quotes::Quotes;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}
#[pymethods]
impl Quotes {
    #[new]
    fn new() -> Self {
        Self::default()
    }
    fn merge_snapshot(&self, mut quote: PriceData) -> PriceData {
        let mut cache = self.lock();
        cache.apply(&mut quote.0, false);
        PriceData::from(cache.rows[&quote.row.0].book.clone().unwrap())
    }

    fn __getitem__(&self, symbol: &str) -> PyResult<PriceData> {
        self.get(symbol)
            .map(PriceData::from)
            .ok_or_else(|| PyKeyError::new_err(symbol.to_owned()))
    }
    fn __contains__(&self, symbol: &str) -> bool {
        self.lock()
            .rows
            .get(symbol)
            .is_some_and(|r| r.book.is_some())
    }
    pub(super) fn snapshot(&self, symbols: Vec<String>) -> HashMap<String, PriceData> {
        let cache = self.lock();
        symbols
            .into_iter()
            .filter_map(|s| {
                cache
                    .rows
                    .get(&s)?
                    .book
                    .clone()
                    .map(|quote| (s, PriceData::from(quote)))
            })
            .collect()
    }
    #[pyo3(signature=(symbol=None))]
    fn clear(&self, symbol: Option<&str>) {
        let mut cache = self.lock();
        cache.changes = None;
        let rows = &mut cache.rows;
        if let Some(s) = symbol {
            rows.remove(s);
        } else {
            rows.clear();
        }
    }

    fn update(&self, mut quote: PriceData) {
        self.apply(&mut quote.0, false);
    }
    #[pyo3(name = "get")]
    fn py_get(&self, symbol: &str) -> Option<PriceData> {
        self.get(symbol).map(PriceData::from)
    }
    #[pyo3(name = "last")]
    fn py_last(&self, symbol: &str) -> Option<PriceData> {
        self.last(symbol).map(PriceData::from)
    }
}
