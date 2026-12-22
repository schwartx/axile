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

fn gm_parts(symbol: &str) -> Option<(&str, &'static str, &'static str)> {
    let (left, right) = symbol.split_once('.')?;
    let (exchange, native) = [("SH", "SHSE"), ("SZ", "SZSE"), ("BJ", "BJSE")]
        .into_iter()
        .find(|&(exchange, native)| left == native || right == exchange)?;
    let code = if left == native { right } else { left };
    (code.len() == 6 && code.bytes().all(|c| c.is_ascii_digit()))
        .then_some((code, exchange, native))
}

fn required_gm_parts(symbol: &str) -> PyResult<(&str, &'static str, &'static str)> {
    gm_parts(symbol)
        .ok_or_else(|| PyValueError::new_err(format!("GM 股票代码格式或交易所不受支持: {symbol}")))
}

/// 规划阶段使用已统一的账户代码。北交所沿用未指定价位的处理。
pub(super) fn gm_tick_size(symbol: &str) -> Option<f64> {
    let (code, exchange) = symbol.split_once('.')?;
    if !matches!(exchange, "SH" | "SZ") {
        return None;
    }
    let small = code.starts_with('5')
        || code.starts_with("12")
        || (exchange == "SZ" && (code.starts_with("158") || code.starts_with("159")));
    Some(if small { 0.001 } else { 0.01 })
}

/// 统一 GM 与策略使用的 A 股代码。
#[pyclass(frozen, name = "GMSymbolResolver", module = "axile.brokers.gm.symbols")]
pub(super) struct GmSymbolResolver;

#[pymethods]
impl GmSymbolResolver {
    #[new]
    fn new() -> Self {
        Self
    }

    /// 生成柜台代码。
    fn to_gm(&self, symbol: &str) -> PyResult<String> {
        let (code, _, native) = required_gm_parts(symbol)?;
        Ok(format!("{native}.{code}"))
    }

    /// 校验并生成账户代码。
    fn normalize(&self, symbol: &str) -> PyResult<String> {
        let (code, exchange, _) = required_gm_parts(symbol)?;
        Ok(format!("{code}.{exchange}"))
    }

    fn tick_size(&self, symbol: &str) -> PyResult<Option<f64>> {
        Ok(gm_tick_size(&self.normalize(symbol)?))
    }

    /// 转换已知股票代码，保留其他品种。
    fn to_axile(&self, symbol: &str) -> String {
        match gm_parts(symbol) {
            Some((code, exchange, _)) => format!("{code}.{exchange}"),
            None => symbol.into(),
        }
    }
}

pub(super) enum SymbolResolver {
    Futures(Option<i32>),
    Gm,
    Plugin(Option<Py<PyAny>>),
}

impl SymbolResolver {
    fn new(broker: &str, year: Option<i32>) -> PyResult<Self> {
        if domestic(broker) {
            return Ok(Self::Futures(year));
        }
        match broker {
            "gm" => Ok(Self::Gm),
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
            Self::Gm => Ok(GmSymbolResolver.to_axile(raw)),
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
        let name = match resolver {
            SymbolResolver::Gm => GmSymbolResolver.normalize(raw)?,
            _ => resolver.canonical(raw)?,
        };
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
