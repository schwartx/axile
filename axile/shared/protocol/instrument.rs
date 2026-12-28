//! 标准合约只使用交易所和原生代码作为标识。
use crate::{pb::Instrument, runtime::clock};
use axile_storage::{
    error::AnalysisError,
    instrument_catalog::{self, params},
};
use serde_json::{json, Value};
use std::collections::HashMap;

pub const FUTURES_EXCHANGES: [&str; 6] = ["CFFEX", "SHFE", "DCE", "CZCE", "INE", "GFEX"];

fn product_key(exchange: &str, code: &str) -> String {
    format!("{exchange}.{code}")
}

pub fn products() -> Value {
    let rows = axile_storage::instrument_catalog::PRODUCTS
        .iter()
        .map(|p| json!({"code":p.0,"name":p.3,"key":product_key(p.1, p.2)}))
        .collect();
    Value::Array(rows)
}

pub fn product_keys(codes: Vec<String>) -> Result<Vec<String>, &'static str> {
    let mut keys = Vec::new();
    for code in codes {
        let p = axile_storage::instrument_catalog::PRODUCTS
            .iter()
            .find(|p| p.0.eq_ignore_ascii_case(code.trim()))
            .ok_or("请选择有效的期货品种")?;
        let key = product_key(p.1, p.2);
        if !keys.contains(&key) {
            keys.push(key);
        }
    }
    Ok(keys)
}

pub fn catalog_now() -> clock::Local {
    clock::installed()
        .unwrap_or_else(|| clock::Clock::new(None))
        .shanghai()
}

pub fn catalog_date() -> String {
    catalog_now().format("%Y%m%d").to_string()
}

pub fn is_domestic_future(kind: &str) -> bool {
    matches!(kind, "futures" | "integer_futures")
}

pub type Rows = HashMap<String, Instrument>;

pub fn load(path: &str, date: &str, keys: &[String]) -> Result<Rows, AnalysisError> {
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
            open_min_limit: r.get(15)?,
            open_max_limit: r.get(16)?,
            open_min_market: r.get(17)?,
            open_max_market: r.get(18)?,
        })
    })? {
        row.validate_at(date)
            .map_err(|e| AnalysisError::new("INSTRUMENT_CATALOG", e))?;
        rows.insert(row.key(), row);
    }
    Ok(rows)
}

pub fn save(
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
                r.open_min_limit,
                r.open_max_limit,
                r.open_min_market,
                r.open_max_market,
            ])
        },
    )
}

pub fn unique<T>(key: &str, mut matches: impl Iterator<Item = T>) -> Result<Option<T>, String> {
    let first = matches.next();
    if matches.next().is_some() {
        return Err(format!("合约代码存在交易所歧义: {key}"));
    }
    Ok(first)
}

impl Instrument {
    pub fn lookup<'a>(rows: &'a Rows, key: &str) -> Result<Option<&'a Self>, String> {
        if let Some(row) = rows.get(key) {
            return Ok(Some(row));
        }
        unique(key, rows.values().filter(|r| r.symbol == key))
    }

    pub fn current(&self, date: &str) -> bool {
        self.expiry.is_empty() || self.expiry.as_str() >= date
    }

    pub fn validate_at(&self, date: &str) -> Result<(), String> {
        if !FUTURES_EXCHANGES.contains(&self.exchange.as_str())
            || self.symbol.is_empty()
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
}

impl Instrument {
    pub fn key(&self) -> String {
        format!("{}.{}", self.exchange, self.symbol)
    }
}
