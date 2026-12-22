//! 预览、交易计划和组合权重换算共用相同的账本输入。
use super::planning::{volume_bounds, Bounds};
use super::price::PyPrice;
use super::Ledger;
use crate::{pb::Instrument, runtime::Account};
use axile_accounting::sizing::{Sizing, Specification};
use axile_storage::python::json_to_py;
use pyo3::{exceptions::PyValueError, prelude::*, types::PyDict};
use serde_json::{json, Value};
use std::{borrow::Cow, collections::HashMap, sync::LazyLock};

pub(in crate::runtime) enum Price<'py> {
    Ready(Specification, Option<Bound<'py, PyAny>>),
    Rejected(Bound<'py, PyAny>, Option<String>),
}

pub(in crate::runtime) fn rules(rule: Option<&Value>, quantity: bool) -> Cow<'_, Value> {
    static EMPTY: LazyLock<Value> = LazyLock::new(|| json!({}));
    static QUANTITY: LazyLock<Value> = LazyLock::new(|| json!({"sizing_mode":"quantity"}));
    let Some(rule) = rule else {
        return Cow::Borrowed(if quantity { &QUANTITY } else { &EMPTY });
    };
    let mut rule = Cow::Borrowed(rule);
    if quantity && rule["sizing_mode"] != "quantity" {
        rule.to_mut()["sizing_mode"] = "quantity".into();
    }
    rule
}

pub(in crate::runtime) fn order_cap(value: &Value) -> PyResult<Option<u64>> {
    if value.is_null() {
        return Ok(None);
    }
    let limit = value
        .as_i64()
        .or_else(|| value.as_str()?.trim().parse().ok())
        .or_else(|| value.as_f64().filter(|n| n.fract() == 0.).map(|n| n as i64))
        .ok_or_else(|| PyValueError::new_err("max_single_order_size: 数量限制必须是整数"))?;
    Ok((limit > 0).then_some(limit as u64))
}

impl Instrument {
    pub(super) fn bounds(&self, market: bool) -> Bounds {
        let positive = |n: Option<i32>| n.filter(|v| *v > 0).map(|v| v as u64);
        if market {
            (positive(self.min_market), positive(self.max_market))
        } else {
            (positive(self.min_limit), positive(self.max_limit))
        }
    }
}

pub(in crate::runtime) fn check_volume(
    row: &Instrument,
    quantity: f64,
    market: bool,
    cap: Option<u64>,
) -> PyResult<()> {
    if quantity <= 0. || quantity.fract() != 0. {
        return Err(PyValueError::new_err("委托数量必须为正整数手"));
    }
    let lots = quantity as u64;
    let (min, max) = volume_bounds(row.bounds(market), cap).map_err(PyValueError::new_err)?;
    if let Some(low) = min.filter(|n| lots < *n) {
        return Err(PyValueError::new_err(format!(
            "下单数量 {lots} 低于合约最小数量 {low}"
        )));
    }
    if let Some(high) = max.filter(|n| lots > *n) {
        return Err(PyValueError::new_err(format!(
            "下单数量 {lots} 超过单笔上限 {high}"
        )));
    }
    Ok(())
}

// 柜台决定参考价来源，本地股票只沿用整手定量，不套用 GM 的竞价参考价。
pub(in crate::runtime) struct Pricing<'a, 'py> {
    owner: &'a Bound<'py, PyAny>,
    assets: &'a Bound<'py, PyAny>,
    stock_reference: bool,
    stock: Option<Stock>,
    integer_futures: bool,
}

enum Stock {
    Gm,
    Local,
}

impl Stock {
    fn specification(&self, symbol: &str, rule: &Value, price: f64) -> PyResult<Specification> {
        let lot = match self {
            Self::Gm => rule.get("一手数量"),
            Self::Local => rule.get("最小交易单位"),
        };
        let step = match lot {
            None => 100.,
            Some(Value::Number(n)) => n.as_f64().unwrap(),
            Some(Value::Bool(b)) => f64::from(*b),
            Some(_) if matches!(self, Self::Gm) => 100.,
            Some(v) => v
                .as_str()
                .and_then(|s| s.trim().parse().ok())
                .ok_or_else(|| PyValueError::new_err("最小交易单位必须是数字"))?,
        };
        let kind = match symbol.rsplit_once('.') {
            Some((_, "SH" | "SZ" | "BJ")) => "stock",
            _ => "board_lot",
        };
        let mode = if rule["sizing_mode"] == "quantity" {
            "quantity"
        } else {
            "weight"
        };
        Ok((
            kind.into(),
            mode.into(),
            price,
            1.,
            Some(step),
            None,
            None,
            None,
            None,
        ))
    }
}

impl<'a, 'py> Pricing<'a, 'py> {
    pub(in crate::runtime) fn new(
        owner: &'a Bound<'py, PyAny>,
        assets: &'a Bound<'py, PyAny>,
    ) -> PyResult<Self> {
        let account = crate::runtime::api::account(owner)?;
        let descriptor = account.descriptor();
        let stock = if account.broker_type == "gm" {
            Some(Stock::Gm)
        } else if descriptor["signal"] == true
            && owner.getattr("broker")?.getattr("stock")?.is_truthy()?
        {
            Some(Stock::Local)
        } else {
            None
        };
        Ok(Self {
            owner,
            assets,
            stock_reference: descriptor["session"] == "cn_stock",
            stock,
            integer_futures: account.broker_type == "tq",
        })
    }

    pub(in crate::runtime) fn price(
        &self,
        symbol: &str,
        weight: f64,
        rule: &Value,
        instrument: Option<&Instrument>,
        quote: Option<&Py<PyPrice>>,
        fixed: Option<f64>,
    ) -> PyResult<Price<'py>> {
        let owner = self.owner;
        let assets = self.assets;
        let py = owner.py();
        let mode = rule["sizing_mode"].as_str().unwrap_or("weight");
        let price = if let Some(price) = fixed {
            price
        } else if weight == 0. {
            0.
        } else {
            let (price, error) = if let Some(tick) = quote {
                let q = tick.get();
                (
                    if self.stock_reference {
                        q.stock_reference_price()
                    } else {
                        q.row.1
                    },
                    super::context::quote_error(owner, symbol, quote, "sizing")?,
                )
            } else {
                (0., Some("缺少行情数据".to_owned()))
            };
            if let Some(error) = error {
                let code = if quote.is_none() {
                    "COMMON.SIZING.MISSING_MARKET_DATA"
                } else if !price.is_finite() || price <= 0. {
                    "COMMON.SIZING.INVALID_PRICE"
                } else {
                    "COMMON.MARKET_DATA.UNAVAILABLE"
                };
                let equity = assets.getattr("total_asset")?.extract()?;
                let size = Sizing {
                    mode: mode.into(),
                    weight: if mode == "quantity" { 0. } else { weight },
                    price: None,
                    multiplier: None,
                    minimum: None,
                    values: (
                        equity,
                        (mode == "quantity").then_some(weight),
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                        code,
                    ),
                };
                let rejection = super::output::TargetSizingDecision::from_sizing(py, symbol, size)?;
                return Ok(Price::Rejected(
                    Bound::new(py, rejection)?.into_any(),
                    Some(error),
                ));
            }
            price
        };
        if let Some(row) = instrument {
            let (kind, mode, step, precision) = if self.integer_futures {
                ("integer_futures", mode, 1., None)
            } else {
                let step = rule["最小交易单位"].as_f64().unwrap_or(1.);
                let precision = rule["quantity_precision"]
                    .as_i64()
                    .map(i32::try_from)
                    .transpose()
                    .map_err(|_| PyValueError::new_err("数量精度超出范围"))?;
                (
                    "futures",
                    if mode == "quantity" { mode } else { "weight" },
                    step,
                    precision,
                )
            };
            return Ok(Price::Ready(
                (
                    kind.into(),
                    mode.into(),
                    price,
                    row.multiplier,
                    Some(step),
                    precision,
                    None,
                    None,
                    None,
                ),
                None,
            ));
        }
        if let Some(stock) = &self.stock {
            return Ok(Price::Ready(
                stock.specification(symbol, rule, price)?,
                None,
            ));
        }
        let plugin = py.import("axile.shared.pricing")?;
        let spec = plugin.call_method1(
            "sizing_inputs",
            (owner, symbol, weight, price, assets, json_to_py(py, rule)?),
        )?;
        if !spec.is_instance(&plugin.getattr("Pricing")?)? {
            return Ok(Price::Rejected(spec, None));
        }
        let conversion = spec.is_instance(&plugin.getattr("ConvertedPricing")?)?;
        Ok(Price::Ready(spec.extract()?, conversion.then_some(spec)))
    }
}

#[test]
fn stock_sizing_keeps_broker_lots_and_target_mode() {
    let rules = json!({"一手数量": 200, "最小交易单位": "50", "sizing_mode": "quantity"});
    let gm = Stock::Gm.specification("920000.BJ", &rules, 10.).unwrap();
    let local = Stock::Local
        .specification("600000.SH", &rules, 10.)
        .unwrap();
    assert_eq!((&*gm.0, &*gm.1, gm.4), ("stock", "quantity", Some(200.)));
    assert_eq!(local.4, Some(50.));
    let other = Stock::Local.specification("other", &json!({}), 0.).unwrap();
    assert_eq!(
        (&*other.0, &*other.1, other.4),
        ("board_lot", "weight", Some(100.))
    );
}

pub(in crate::runtime) fn quote<'py>(
    quotes: &Bound<'py, PyDict>,
    key: impl IntoPyObject<'py>,
) -> PyResult<Option<Py<PyPrice>>> {
    match quotes.get_item(key)? {
        Some(row) if !row.is_none() => Ok(Some(row.cast_into::<PyPrice>()?.unbind())),
        _ => Ok(None),
    }
}

pub(in crate::runtime) fn quotes<'py>(
    broker: &Bound<'py, PyAny>,
    symbols: Vec<&str>,
    prepared: bool,
) -> PyResult<Bound<'py, PyDict>> {
    if symbols.is_empty() {
        return Ok(PyDict::new(broker.py()));
    }
    let method = if prepared {
        "get_market_data"
    } else {
        "read_quotes"
    };
    Ok(broker
        .call_method1(method, (symbols,))?
        .cast_into::<PyDict>()?)
}

pub(in crate::runtime) fn size_weights<'py>(
    py: Python<'py>,
    account: &Account,
    weights: &Bound<'py, PyDict>,
    assets: &Bound<'py, PyAny>,
    cache: &Bound<'py, PyDict>,
    reference: Option<&Bound<'py, PyAny>>,
) -> PyResult<Bound<'py, PyDict>> {
    let owner = account.broker.runtime.get().unwrap().bind(py);
    let names: Vec<String> = weights.keys().extract()?;
    let keys: Vec<_> = names.iter().map(String::as_str).collect();
    let instruments = account
        .broker
        .catalog
        .get()
        .unwrap()
        .prepare(py, &keys, &HashMap::new())?;
    let mut pending = Vec::new();
    let mut rows = Vec::new();
    for raw in &names {
        let instrument = instruments.get(raw);
        let symbol = instrument.map_or(raw.as_str(), |row| row.symbol.as_str());
        let weight: f64 = weights.get_item(raw)?.unwrap().extract()?;
        if weight != 0. && !cache.contains((symbol, reference.is_some()))? {
            if let Some(read) = reference {
                cache.set_item((symbol, true), read.call1((symbol,))?)?;
            } else {
                pending.push(symbol);
            }
        }
        rows.push((raw, symbol, weight, instrument));
    }
    if !pending.is_empty() {
        for (symbol, quote) in
            quotes(&owner.getattr("broker")?, pending, !instruments.is_empty())?.iter()
        {
            cache.set_item((symbol, false), quote)?;
        }
    }
    let mut inputs = Vec::new();
    let mut conversions = Vec::new();
    let empty = json!({});
    let pricing = Pricing::new(owner, assets)?;
    for (raw, symbol, weight, instrument) in &rows {
        let tick = quote(cache, (*symbol, reference.is_some()))?;
        match pricing.price(symbol, *weight, &empty, *instrument, tick.as_ref(), None)? {
            Price::Ready(spec, converted) => {
                if let Some(item) = converted {
                    conversions.push((raw.to_string(), item));
                }
                inputs.push((symbol.to_string(), *weight, spec));
            }
            Price::Rejected(row, _) => {
                return Err(PyValueError::new_err(format!(
                    "{symbol} 无法换算账户权重，{}",
                    row.getattr("reason_code")?
                )))
            }
        }
    }
    let book = account.broker.ledger.bind(py).cast::<Ledger>()?;
    let result = super::executor::weight_decisions(book, inputs, names)?;
    for (symbol, spec) in conversions {
        spec.call_method1("annotate", (result.get_item(symbol)?.unwrap(),))?;
    }
    Ok(result)
}
