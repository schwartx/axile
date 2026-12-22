//! 标准合约只使用交易所和原生代码作为标识。
use crate::{pb::Instrument, runtime::clock};
use axile_storage::{
    error::AnalysisError,
    instrument_catalog::{self, params},
    python::json_to_py,
};
use pyo3::{exceptions::PyValueError, prelude::*};
use serde_json::{json, Value};
use std::collections::HashMap;

#[pyfunction]
pub(crate) fn catalog_products(py: Python<'_>) -> PyResult<Py<PyAny>> {
    let rows = axile_storage::instrument_catalog::PRODUCTS
        .iter()
        .map(|p| json!({"code":p.0,"name":p.3}))
        .collect();
    json_to_py(py, &Value::Array(rows))
}

pub(crate) fn product_keys(codes: Vec<String>) -> PyResult<Vec<String>> {
    let mut keys = Vec::new();
    for code in codes {
        let p = axile_storage::instrument_catalog::PRODUCTS
            .iter()
            .find(|p| p.0.eq_ignore_ascii_case(code.trim()))
            .ok_or_else(|| PyValueError::new_err("请选择有效的期货品种"))?;
        let key = format!("{}.{}", p.1, p.2);
        if !keys.contains(&key) {
            keys.push(key);
        }
    }
    Ok(keys)
}

pub(crate) fn catalog_now() -> clock::Local {
    clock::installed()
        .unwrap_or_else(|| clock::Clock::new(None))
        .shanghai()
}

pub(crate) fn catalog_date() -> String {
    catalog_now().format("%Y%m%d").to_string()
}

#[pyfunction(signature=(symbol,reference_year=None))]
pub(crate) fn normalize_catalog_symbol(symbol: &str, reference_year: Option<i32>) -> String {
    let local = symbol.strip_prefix("CZCE.").unwrap_or(symbol);
    let n = local.bytes().take_while(u8::is_ascii_alphabetic).count();
    let rest = &local[n..];
    if n == 0
        || rest.bytes().take_while(u8::is_ascii_digit).count() != 4
        || !axile_accounting::china_futures::local_product(&local[..n], "CZCE")
            .is_some_and(|(_, p, _)| p == &local[..n])
    {
        return symbol.into();
    }
    let suffix = &rest[4..];
    if !suffix.is_empty()
        && !(suffix.starts_with(['C', 'P'])
            && suffix.len() > 1
            && suffix[1..].bytes().all(|b| b.is_ascii_digit()))
    {
        return symbol.into();
    }
    let year = reference_year.unwrap_or_else(|| chrono::Datelike::year(&catalog_now()));
    let requested = 2000 + rest[..2].parse::<i32>().unwrap();
    if (2000 + requested % 10..2100)
        .step_by(10)
        .min_by_key(|v| (v - year).abs())
        != Some(requested)
    {
        return symbol.into();
    }
    format!("{}{}", &symbol[..symbol.len() - rest.len()], &rest[1..])
}

pub(crate) fn domestic(broker: &str) -> bool {
    matches!(broker, "ctp" | "tq")
}

#[pyfunction(signature=(symbol,reference_year=None))]
pub(crate) fn axile_symbol(symbol: &str, reference_year: Option<i32>) -> String {
    match symbol.split_once('.') {
        Some(("CZCE", local)) => normalize_catalog_symbol(local, reference_year),
        Some(("SHFE" | "CFFEX" | "INE" | "DCE" | "GFEX", local)) => local.into(),
        Some(_) => symbol.into(),
        None => normalize_catalog_symbol(symbol, reference_year),
    }
}

pub(crate) type Rows = HashMap<String, Instrument>;

pub(crate) fn load(path: &str, date: &str, keys: &[String]) -> Result<Rows, AnalysisError> {
    if keys.is_empty() {
        return Ok(Rows::new());
    }
    let mut rows = Rows::new();
    for row in instrument_catalog::load(path, date, keys, |r| {
        Ok(Instrument {
            exchange: r.get(0)?,
            symbol: r.get(1)?,
            kind: r.get(2)?,
            multiplier: r.get(3)?,
            tick: r.get(4)?,
            expiry: r.get(5)?,
            underlying: r.get(6)?,
            product: r.get(7)?,
            strike: r.get(8)?,
            option_type: r.get(9)?,
            min_limit: r.get(10)?,
            max_limit: r.get(11)?,
            min_market: r.get(12)?,
            max_market: r.get(13)?,
            limits_day: r.get(14)?,
        })
    })? {
        row.validate_at(date)
            .map_err(|e| AnalysisError::new("INSTRUMENT_CATALOG", e))?;
        rows.insert(row.key(), row);
    }
    Ok(rows)
}

pub(crate) fn save(
    path: &str,
    rows: &[Instrument],
    source: &str,
    updated: i64,
) -> Result<std::collections::HashSet<String>, AnalysisError> {
    instrument_catalog::save(
        path,
        rows.iter(),
        |r| (&r.exchange, &r.symbol),
        |insert, r| {
            insert.execute(params![
                r.exchange,
                r.symbol,
                r.kind,
                r.expiry,
                r.multiplier,
                r.tick,
                (!r.underlying.is_empty()).then_some(&r.underlying),
                (!r.product.is_empty()).then_some(&r.product),
                source,
                updated,
                r.strike,
                r.option_type,
                r.min_limit,
                r.max_limit,
                r.min_market,
                r.max_market,
                r.limits_day,
            ])
        },
    )
}

fn unique<T>(key: &str, mut matches: impl Iterator<Item = T>) -> Result<Option<T>, String> {
    let first = matches.next();
    if matches.next().is_some() {
        return Err(format!("合约代码存在交易所歧义: {key}"));
    }
    Ok(first)
}

impl Instrument {
    pub(crate) fn lookup<'a>(rows: &'a Rows, key: &str) -> Result<Option<&'a Self>, String> {
        if key.contains('.') {
            return Ok(rows.get(key));
        }
        unique(key, rows.values().filter(|r| r.symbol == key))
    }

    pub(crate) fn current(&self, date: &str) -> bool {
        self.expiry.is_empty() || self.expiry.as_str() >= date
    }

    pub(crate) fn validate_at(&self, date: &str) -> Result<(), String> {
        if !matches!(
            self.exchange.as_str(),
            "CFFEX" | "SHFE" | "DCE" | "CZCE" | "INE" | "GFEX"
        ) || self.symbol.is_empty()
            || !matches!(self.kind.as_str(), "FUTURE" | "OPTION")
        {
            return Err(format!("无效合约标识或类型: {}", self.key()));
        }
        if ![self.multiplier, self.tick]
            .into_iter()
            .all(|n| n.is_finite() && n > 0.)
        {
            return Err(format!("合约基础规格缺失: {}", self.key()));
        }
        if self.strike.is_some_and(|v| !v.is_finite()) {
            return Err(format!("合约行权价无效: {}", self.key()));
        }
        if !self.current(date) {
            return Err(format!("合约已下市: {}", self.key()));
        }
        Ok(())
    }

    pub(crate) fn dependency(&self) -> Option<String> {
        (self.kind == "OPTION" && !self.underlying.is_empty())
            .then(|| format!("{}.{}", self.exchange, self.underlying))
    }
}

#[pymethods]
impl Instrument {
    // 独立行情与连接检测只解析 SDK 返回的在市代码，不构造缺少规格的合约。
    #[staticmethod]
    fn resolve_keys(symbols: Vec<String>, keys: Vec<String>) -> PyResult<Vec<String>> {
        let year = chrono::Datelike::year(&catalog_now());
        symbols
            .into_iter()
            .map(|symbol| {
                let key = normalize_catalog_symbol(&symbol, Some(year));
                let matches = keys.iter().filter(|k| {
                    **k == key || k.split_once('.').is_some_and(|(_, local)| local == key)
                });
                unique(&key, matches)
                    .map_err(PyValueError::new_err)?
                    .cloned()
                    .ok_or_else(|| PyValueError::new_err(format!("合约资料不存在: {symbol}")))
            })
            .collect()
    }

    #[new]
    #[pyo3(signature=(exchange,symbol,kind,multiplier,tick,expiry="",*,product="",underlying="",strike=None,option_type="",min_limit=None,max_limit=None,min_market=None,max_market=None))]
    fn new(
        exchange: String,
        symbol: String,
        kind: &str,
        multiplier: f64,
        tick: f64,
        expiry: &str,
        product: &str,
        underlying: &str,
        strike: Option<f64>,
        option_type: &str,
        min_limit: Option<i32>,
        max_limit: Option<i32>,
        min_market: Option<i32>,
        max_market: Option<i32>,
    ) -> Self {
        Self {
            exchange,
            symbol,
            kind: kind.into(),
            multiplier,
            tick,
            expiry: expiry.into(),
            product: product.into(),
            underlying: underlying.into(),
            strike,
            option_type: option_type.into(),
            min_limit,
            max_limit,
            min_market,
            max_market,
            ..Default::default()
        }
    }
    #[getter]
    pub(crate) fn key(&self) -> String {
        format!("{}.{}", self.exchange, self.symbol)
    }
}
