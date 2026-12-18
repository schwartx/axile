//! GM 证券代码转换。
use axile_accounting::channels::gm::Symbol;
use pyo3::{exceptions::PyValueError, prelude::*};

fn required(raw: &str) -> PyResult<Symbol<'_>> {
    Symbol::parse(raw)
        .ok_or_else(|| PyValueError::new_err(format!("GM 股票代码格式或交易所不受支持: {raw}")))
}

#[pyclass(frozen, module = "axile.server._native._trading")]
pub(super) struct GMSymbolResolver;

#[pymethods]
impl GMSymbolResolver {
    #[new]
    fn new() -> Self {
        Self
    }

    fn to_gm(&self, symbol: &str) -> PyResult<String> {
        Ok(required(symbol)?.gm())
    }

    fn normalize(&self, symbol: &str) -> PyResult<String> {
        Ok(required(symbol)?.axile())
    }

    fn to_axile(&self, symbol: &str) -> String {
        Symbol::parse(symbol).map_or_else(|| symbol.to_owned(), |s| s.axile())
    }
}
