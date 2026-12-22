//! 交易目标、风控名单和目标展示共用柜台代码。交易所限定只属于本次请求。
use super::{db, Account, Result};
use crate::instrument::{axile_symbol, domestic, normalize_catalog_symbol};
use axile_accounting::engine::futures_scope;
use axile_storage::{
    error::AnalysisError,
    python::{json_to_py, raise},
};
use chrono::Datelike;
use pyo3::{exceptions::PyValueError, prelude::*};
use serde_json::Value;
use std::collections::{HashMap, HashSet};

type Keys = HashMap<String, String>;

pub(super) enum SymbolResolver {
    Futures(Option<i32>),
    Plugin(Option<Py<PyAny>>),
}

impl SymbolResolver {
    fn new(broker: &str, year: Option<i32>) -> PyResult<Self> {
        if domestic(broker) {
            return Ok(Self::Futures(year));
        }
        match broker {
            "" => Ok(Self::Plugin(None)),
            _ => Python::attach(|py| {
                let convert = py
                    .import("axile.brokers.registry")?
                    .call_method1("symbol_converter", (broker,))?;
                Ok(Self::Plugin(convert.extract()?))
            }),
        }
    }

    pub(super) fn canonical(&self, raw: &str) -> PyResult<String> {
        match self {
            Self::Futures(year) => Ok(axile_symbol(raw, *year)),
            Self::Plugin(None) => Ok(raw.into()),
            Self::Plugin(Some(convert)) => {
                Python::attach(|py| convert.bind(py).call1((raw,))?.extract())
            }
        }
    }
}

pub(super) fn resolve(
    broker: &str,
    fields: &mut Value,
    year: Option<i32>,
) -> PyResult<(bool, Keys)> {
    let resolver = SymbolResolver::new(broker, year)?;
    let futures = matches!(resolver, SymbolResolver::Futures(_));
    let mut keys = Keys::new();
    let mut code = |raw: &str| -> PyResult<String> {
        let name = resolver.canonical(raw)?;
        if futures && raw.contains('.') {
            let key = normalize_catalog_symbol(raw, year);
            if keys
                .insert(name.clone(), key.clone())
                .is_some_and(|old| old != key)
            {
                return Err(crate::supervisor::catalog::CatalogError::new_err((
                    format!("合约代码存在交易所歧义: {name}"),
                    "CATALOG.AMBIGUOUS",
                )));
            }
        }
        Ok(name)
    };
    for field in ["curr_target", "last_target", "trade_rules"] {
        let mut mapped = serde_json::Map::new();
        let mut sources = Keys::new();
        if let Some(values) = fields[field].as_object_mut() {
            for (raw, value) in std::mem::take(values) {
                let name = code(&raw)?;
                if let Some(old) = mapped.get(&name) {
                    if old != &value {
                        return Err(PyValueError::new_err(format!(
                            "{broker} 代码 {} 与 {raw} 都对应 {name}，但配置不一致",
                            sources[&name]
                        )));
                    }
                } else {
                    sources.insert(name.clone(), raw);
                    mapped.insert(name, value);
                }
            }
        }
        fields[field] = Value::Object(mapped);
    }
    let mut controls = false;
    for field in [
        "forbidden_symbols",
        "risk_symbols",
        "portfolio_closed_symbols",
        "held",
    ] {
        if field == "held" && fields[field].is_null() {
            continue;
        }
        let mut seen = HashSet::new();
        let mut names = vec![];
        for raw in fields[field].as_array().into_iter().flatten() {
            let raw = raw
                .as_str()
                .ok_or_else(|| PyValueError::new_err("合约代码必须是字符串"))?;
            let name = if futures && field != "held" && futures_scope(raw).as_deref() == Some(raw) {
                controls = true;
                raw.to_owned()
            } else {
                code(raw)?
            };
            if seen.insert(name.clone()) {
                names.push(Value::String(name));
            }
        }
        fields[field] = Value::Array(names);
    }
    Ok((controls, keys))
}

impl Account {
    pub(super) fn resolve_symbols(&self, fields: &mut Value) -> Result<(bool, Keys)> {
        Ok(resolve(
            &self.broker_type,
            fields,
            Some(self.clock.shanghai().year()),
        )?)
    }
    pub(super) fn symbol_resolver(&self) -> PyResult<SymbolResolver> {
        SymbolResolver::new(&self.broker_type, Some(self.clock.shanghai().year()))
    }
    pub(super) fn canonical(&self, symbol: &str) -> Result<String> {
        Ok(self.symbol_resolver()?.canonical(symbol)?)
    }
}

#[pyfunction]
pub(super) fn account_target_view(
    py: Python<'_>,
    path: &str,
    request_json: &str,
) -> PyResult<Py<PyAny>> {
    let request: Value =
        serde_json::from_str(request_json).map_err(|e| PyValueError::new_err(e.to_string()))?;
    let result = py
        .detach(|| target_view(path, &request, None))
        .map_err(raise)?;
    json_to_py(py, &result)
}

pub(super) fn target_view(
    path: &str,
    request: &Value,
    year: Option<i32>,
) -> std::result::Result<Value, AnalysisError> {
    db::target_view(path, request, &|broker, symbols| {
        let error = |e: PyErr| AnalysisError::new("ACCOUNT_TARGET_SYMBOL", e.to_string());
        let resolver = SymbolResolver::new(broker, year).map_err(error)?;
        symbols
            .into_iter()
            .map(|s| {
                let name = resolver.canonical(&s).map_err(error)?;
                Ok((s, name))
            })
            .collect()
    })
}
