//! GM 输入保留 Python 配置对象的相等语义和首次出现顺序。
use super::request::PyInput;
use axile_accounting::channels::gm::Symbol;
use pyo3::{exceptions::PyValueError, prelude::*, types::PyDict};
use std::collections::{HashMap, HashSet};

fn required(raw: &str) -> PyResult<Symbol<'_>> {
    Symbol::parse(raw)
        .ok_or_else(|| PyValueError::new_err(format!("GM 股票代码格式或交易所不受支持: {raw}")))
}

fn mapping<'py>(field: &str, values: &Bound<'py, PyDict>) -> PyResult<Bound<'py, PyDict>> {
    let result = PyDict::new(values.py());
    let mut sources = HashMap::new();
    for (key, value) in values.iter() {
        let raw = key.extract::<String>()?;
        let symbol = required(&raw)?.axile();
        if let Some(old) = result.get_item(&symbol)? {
            if old.ne(&value)? {
                return Err(PyValueError::new_err(format!(
                    "GM 输入字段 {field} 中的代码 {} 与 {raw} 都对应 {symbol}，但配置不一致",
                    sources[&symbol]
                )));
            }
        }
        result.set_item(&symbol, value)?;
        sources.entry(symbol).or_insert(raw);
    }
    Ok(result)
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

    fn to_axile(&self, symbol: &str) -> String {
        Symbol::parse(symbol).map_or_else(|| symbol.to_owned(), |s| s.axile())
    }

    fn normalize_input<'py>(
        &self,
        standard_input: &Bound<'py, PyInput>,
    ) -> PyResult<Bound<'py, PyInput>> {
        let py = standard_input.py();
        let update = PyDict::new(py);
        for field in [
            "curr_target",
            "last_target",
            "symbol_algorithms",
            "trade_rules",
        ] {
            let values = standard_input.getattr(field)?;
            update.set_item(field, mapping(field, values.cast::<PyDict>()?)?)?;
        }
        for field in ["forbidden_symbols", "risk_symbols"] {
            let mut seen = HashSet::new();
            let mut symbols = Vec::new();
            for raw in standard_input.getattr(field)?.extract::<Vec<String>>()? {
                let symbol = required(&raw)?.axile();
                if seen.insert(symbol.clone()) {
                    symbols.push(symbol);
                }
            }
            update.set_item(field, symbols)?;
        }
        let kwargs = PyDict::new(py);
        kwargs.set_item("update", update)?;
        Ok(py
            .import("axile.common.serialization")?
            .call_method("copy_data", (standard_input,), Some(&kwargs))?
            .cast_into::<PyInput>()?)
    }
}
