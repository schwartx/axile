//! 预览、交易计划和组合权重换算共用相同的账本输入。
#[cfg(feature = "python")]
use super::assets::PyAssets;
use super::planning::{volume_bounds, Bounds};
use super::price::{validation::Validation, PyPrice};
use crate::runtime::catalog::InstrumentRules;
use crate::{pb::Instrument, runtime::Account};
use axile_accounting::assets::{Conversion, Header};
use axile_accounting::market::MarketSchedule;
use axile_accounting::sizing::{Sizing, Specification};
#[cfg(feature = "python")]
use pyo3::{exceptions::PyValueError, prelude::*, types::PyDict};
use serde_json::{json, Value};
use std::{borrow::Cow, collections::HashMap, sync::LazyLock};

pub(in crate::runtime) type Quotes = HashMap<String, Option<PyPrice>>;

pub(in crate::runtime) type PricedTarget = (String, f64, Specification, Option<Box<Conversion>>);

pub(in crate::runtime) enum Price {
    Ready(Specification, Option<Box<Conversion>>, Option<f64>),
    Rejected(Sizing, Option<&'static str>),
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

pub(in crate::runtime) fn order_cap(value: &Value) -> crate::runtime::Result<Option<u64>> {
    if value.is_null() {
        return Ok(None);
    }
    let limit = value
        .as_i64()
        .or_else(|| value.as_str()?.trim().parse().ok())
        .or_else(|| value.as_f64().filter(|n| n.fract() == 0.).map(|n| n as i64))
        .ok_or_else(|| {
            crate::runtime::Error::invalid("max_single_order_size: 数量限制必须是整数")
        })?;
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
) -> crate::runtime::Result<()> {
    if quantity <= 0. || quantity.fract() != 0. {
        return Err(crate::runtime::Error::invalid("委托数量必须为正整数手"));
    }
    let lots = quantity as u64;
    let (min, max) =
        volume_bounds(row.bounds(market), cap).map_err(crate::runtime::Error::invalid)?;
    if let Some(low) = min.filter(|n| lots < *n) {
        return Err(crate::runtime::Error::invalid(format!(
            "下单数量 {lots} 低于合约最小数量 {low}"
        )));
    }
    if let Some(high) = max.filter(|n| lots > *n) {
        return Err(crate::runtime::Error::invalid(format!(
            "下单数量 {lots} 超过单笔上限 {high}"
        )));
    }
    Ok(())
}

pub(in crate::runtime) struct Pricing<'a> {
    assets: &'a Header,
    checks: Validation,
    kind: &'a str,
    signal: bool,
    session: HashMap<String, InstrumentRules>,
}

enum Stock {
    Gm,
    Local,
}

impl Stock {
    fn specification(
        &self,
        symbol: &str,
        rule: &Value,
        price: f64,
    ) -> crate::runtime::Result<Specification> {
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
                .ok_or_else(|| crate::runtime::Error::invalid("最小交易单位必须是数字"))?,
        };
        let kind = match symbol.rsplit_once('.') {
            Some((_, "SH" | "SZ" | "BJ")) => "stock",
            _ => "board_lot",
        };
        Ok((
            kind.into(),
            mode(rule).into(),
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

fn precision(rule: &Value) -> crate::runtime::Result<Option<i32>> {
    rule["quantity_precision"]
        .as_i64()
        .map(i32::try_from)
        .transpose()
        .map_err(|_| crate::runtime::Error::invalid("数量精度超出范围"))
}

fn mode(rule: &Value) -> &'static str {
    if rule["sizing_mode"] == "quantity" {
        "quantity"
    } else {
        "weight"
    }
}

impl Instrument {
    pub(super) fn specification(
        &self,
        kind: &str,
        rule: &Value,
        price: f64,
    ) -> crate::runtime::Result<Specification> {
        let (mode, step, precision) = if kind == "integer_futures" {
            (rule["sizing_mode"].as_str().unwrap_or("weight"), 1., None)
        } else {
            (
                mode(rule),
                rule["最小交易单位"].as_f64().unwrap_or(1.),
                precision(rule)?,
            )
        };
        Ok((
            kind.into(),
            mode.into(),
            price,
            self.multiplier,
            Some(step),
            precision,
            None,
            None,
            None,
        ))
    }
}

// 只使用本轮资产快照。即使规划期间指数刷新，委托与审计也保留同一份证据。
fn conversion(assets: &Header, quote: &str) -> crate::runtime::Result<Conversion> {
    let base = &assets.3;
    if quote == base {
        return Ok((quote.into(), base.clone(), 1., None));
    }
    let funds = &assets.6;
    let index = |asset: &str| {
        let row = funds.7.get(asset).ok_or_else(|| {
            crate::runtime::Error::invalid(format!(
                "{asset}USD: missing reference valuation in account snapshot"
            ))
        })?;
        if !row.1.is_finite() || row.1 <= 0. {
            return Err(crate::runtime::Error::invalid(format!(
                "{asset}USD.index: non-finite or non-positive number"
            )));
        }
        Ok(row)
    };
    let b = index(base)?;
    let q = index(quote)?;
    Ok((
        quote.into(),
        base.clone(),
        q.1 / b.1,
        Some((q.clone(), b.clone(), funds.8)),
    ))
}

fn rejected(
    mode: &str,
    weight: f64,
    equity: f64,
    code: &'static str,
    error: Option<&'static str>,
) -> Price {
    let quantity = mode == "quantity";
    Price::Rejected(
        Sizing {
            mode: mode.into(),
            weight: if quantity { 0. } else { weight },
            price: None,
            multiplier: None,
            minimum: None,
            values: (
                equity,
                quantity.then_some(weight),
                None,
                None,
                None,
                None,
                None,
                None,
                code,
            ),
        },
        error,
    )
}

impl Account {
    pub(super) fn instrument_kind(&self) -> &str {
        if self.descriptor()["signal"] != true {
            return self.descriptor()["instrument_kind"].as_str().unwrap();
        }
        match self.market_schedule {
            MarketSchedule::CnStock => "stock",
            MarketSchedule::CnFutures => "futures",
            MarketSchedule::Unrestricted => "spot",
        }
    }
}

impl<'a> Pricing<'a> {
    pub(in crate::runtime) fn new<'s>(
        account: &'a Account,
        assets: &'a Header,
        symbols: impl Iterator<Item = (&'s str, f64)>,
        quotes: &Quotes,
    ) -> crate::runtime::Result<Self> {
        let signal = account.descriptor()["signal"] == true;
        let kind = account.instrument_kind();
        let mut session = HashMap::new();
        if kind == "linear" || kind == "spot" || (signal && kind == "futures") {
            // 缺行情的品种逐项拒绝，不让模拟合约再次查询或中断整批。
            let requested: Vec<_> = symbols
                .filter_map(|(symbol, weight)| {
                    (weight == 0. || quotes.get(symbol).is_some_and(Option::is_some))
                        .then_some(symbol)
                })
                .collect();
            if !requested.is_empty() {
                session = account.broker()?.rules(&requested)?;
            }
        }
        Ok(Self {
            assets,
            checks: Validation::new(account),
            kind,
            signal,
            session,
        })
    }

    fn reference(
        &self,
        symbol: &str,
        quote: Option<&PyPrice>,
    ) -> Result<f64, (&'static str, &'static str)> {
        let Some(q) = quote else {
            return Err(("COMMON.SIZING.MISSING_MARKET_DATA", "缺少行情数据"));
        };
        let price = if self.checks.stock {
            q.stock_reference_price()
        } else {
            q.row.1
        };
        if let Some(error) = self.checks.error(symbol, Some(q), "sizing") {
            let code = if !price.is_finite() || price <= 0. {
                "COMMON.SIZING.INVALID_PRICE"
            } else {
                "COMMON.MARKET_DATA.UNAVAILABLE"
            };
            return Err((code, error));
        }
        Ok(price)
    }

    pub(in crate::runtime) fn price(
        &self,
        symbol: &str,
        weight: f64,
        rule: &Value,
        instrument: Option<&Instrument>,
        quote: Option<&PyPrice>,
        fixed: Option<f64>,
    ) -> crate::runtime::Result<Price> {
        let price = match fixed {
            Some(price) => price,
            None if weight == 0. => 0.,
            None => match self.reference(symbol, quote) {
                Ok(price) => price,
                Err((code, error)) => {
                    return Ok(rejected(
                        mode(rule),
                        weight,
                        self.assets.0,
                        code,
                        Some(error),
                    ))
                }
            },
        };
        if let Some(row) = instrument {
            return Ok(Price::Ready(
                row.specification(self.kind, rule, price)?,
                None,
                Some(row.tick),
            ));
        }
        if self.kind == "stock" {
            let (stock, tick) = if self.signal {
                (
                    Stock::Local,
                    quote
                        .and_then(|q| q.price_tick)
                        .filter(|t| *t != 0.)
                        .or(Some(0.01)),
                )
            } else {
                (Stock::Gm, crate::gm::gm_tick_size(symbol))
            };
            return Ok(Price::Ready(
                stock.specification(symbol, rule, price)?,
                None,
                tick,
            ));
        }
        let row = self
            .session
            .get(symbol)
            .ok_or_else(|| crate::runtime::Error::invalid(format!("缺少合约资料: {symbol}")))?;
        let notional = if weight == 0. { None } else { row.min_notional };
        if self.kind == "linear" {
            let Some(step) = row.quantity_step.filter(|n| *n > 0.) else {
                return Ok(rejected(
                    mode(rule),
                    weight,
                    self.assets.0,
                    "MISSING_QUANTITY_STEP",
                    None,
                ));
            };
            let quote = row
                .quote_asset
                .as_deref()
                .filter(|q| !q.is_empty())
                .ok_or_else(|| {
                    crate::runtime::Error::invalid(format!("{symbol}: missing quoteAsset metadata"))
                })?;
            let evidence = conversion(self.assets, quote)?;
            let converted = price * evidence.2;
            if price != 0. && (!converted.is_finite() || converted <= 0.) {
                return Err(crate::runtime::Error::invalid(format!(
                    "price in {}: non-finite or non-positive number",
                    evidence.1
                )));
            }
            let spec = (
                self.kind.into(),
                mode(rule).into(),
                converted,
                row.multiplier,
                Some(step),
                None,
                row.min_quantity,
                notional,
                Some(price),
            );
            return Ok(Price::Ready(spec, Some(Box::new(evidence)), row.tick));
        }
        let (step, precision) = if self.signal {
            (row.quantity_step, None)
        } else {
            (
                Some(rule["最小交易单位"].as_f64().unwrap_or(1.)),
                precision(rule)?,
            )
        };
        let spec = (
            self.kind.into(),
            mode(rule).into(),
            price,
            row.multiplier,
            step,
            precision,
            None,
            notional,
            None,
        );
        Ok(Price::Ready(spec, None, row.tick))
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

#[cfg(feature = "python")]
pub(in crate::runtime) fn size_weights<'py>(
    py: Python<'py>,
    account: &Account,
    weights: &Bound<'py, PyDict>,
    assets: &PyAssets,
    cache: &Bound<'py, PyDict>,
    reference: bool,
) -> PyResult<Bound<'py, PyDict>> {
    let broker = account.broker()?;
    let rows = weights
        .iter()
        .map(|(symbol, weight)| Ok((symbol.extract::<String>()?, weight.extract::<f64>()?)))
        .collect::<PyResult<Vec<_>>>()?;
    let instruments =
        py.detach(|| broker.specs(&rows.iter().map(|r| r.0.clone()).collect::<Vec<_>>()))?;
    let mut data = Quotes::new();
    let mut pending = Vec::new();
    for (symbol, weight) in &rows {
        if *weight == 0. {
            continue;
        }
        if let Some(tick) = cache.get_item((symbol, reference))? {
            data.insert(symbol.clone(), tick.extract()?);
        } else {
            pending.push(symbol.as_str());
        }
    }
    if !pending.is_empty() {
        let fresh = py.detach(|| broker.prices(&pending, reference))?;
        for (symbol, tick) in fresh {
            cache.set_item((&symbol, reference), tick.clone())?;
            data.insert(symbol, tick);
        }
    }
    let mut inputs = Vec::new();
    let empty = json!({});
    let pricing = py.detach(|| {
        Pricing::new(
            account,
            &assets.row,
            rows.iter().map(|r| (r.0.as_str(), r.1)),
            &data,
        )
    })?;
    for (symbol, weight) in rows {
        let tick = data.remove(&symbol).flatten();
        let instrument = instruments.get(&symbol);
        match pricing.price(&symbol, weight, &empty, instrument, tick.as_ref(), None)? {
            Price::Ready(spec, conversion, _) => inputs.push((symbol, weight, spec, conversion)),
            Price::Rejected(row, _) => {
                return Err(PyValueError::new_err(format!(
                    "{symbol} 无法换算账户权重，{}",
                    super::output::sizing_reason(&account.broker_type, row.values.8)
                )))
            }
        }
    }
    super::executor::preview_weights(py, account, inputs)
}
