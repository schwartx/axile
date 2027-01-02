//! 预览、交易计划和组合权重换算共用相同的账本输入。
use super::price::{validation::Validation, PriceData};
use crate::runtime::catalog::InstrumentRules;
use crate::{futures_close::FuturesClosePolicy, pb::Instrument, runtime::Account};
use axile_accounting::assets::{Conversion, Header};
use axile_accounting::engine::{OrderLots, Rules};
use axile_accounting::sizing::{QuantityMinimum, Sizing, Specification};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{borrow::Cow, collections::HashMap, sync::LazyLock};

pub type Quotes = HashMap<String, PriceData>;

pub(in crate::runtime) type PricedTarget = (String, f64, Specification, Option<Box<Conversion>>);

pub enum Price {
    Ready(Specification, Option<Box<Conversion>>, Option<f64>),
    Rejected(Sizing, Option<&'static str>),
}

pub fn rules(rule: Option<&Value>, quantity: bool) -> Cow<'_, Value> {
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

pub(in crate::runtime) type Bounds = (Option<u64>, Option<u64>);
fn volume_bounds(bounds: Bounds, cap: Option<u64>) -> crate::runtime::Result<Bounds> {
    let (min, max) = bounds;
    let max = max.into_iter().chain(cap).min();
    if let (Some(low), Some(high)) = (min, max) {
        if low > high {
            return Err(crate::runtime::Error::invalid(format!(
                "有效数量限制冲突: 最小 {low} > 最大 {high}"
            )));
        }
    }
    Ok((min, max))
}

pub(in crate::runtime) fn order_cap(rule: &Value) -> crate::runtime::Result<Option<u64>> {
    let value = &rule["max_single_order_size"];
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

pub(in crate::runtime) fn close_policy(
    config: &Value,
) -> crate::runtime::Result<FuturesClosePolicy> {
    Ok(Option::deserialize(&config["futures_close_policy"])?.unwrap_or_default())
}

impl Account {
    pub(in crate::runtime) fn order_cap(
        &self,
        symbol: &str,
    ) -> crate::runtime::Result<Option<u64>> {
        order_cap(&self.config.lock().unwrap()["trade_rules"][symbol])
    }

    pub(in crate::runtime) fn instrument_exit_rules(
        &self,
        symbol: &str,
        known_tick: Option<f64>,
    ) -> crate::runtime::Result<CloseRules> {
        let rows = self.broker()?.specs(&[symbol.to_owned()])?;
        Contracts::load(self, std::iter::once(symbol))?.exit(symbol, rows.get(symbol), known_tick)
    }
}

#[derive(Clone, Copy)]
pub(in crate::runtime) struct CloseRules {
    pub tick: f64,
    pub lots: OrderLots,
    pub trade_n: u8,
    pub split: bool,
}

impl Instrument {
    pub(in crate::runtime) fn check_trading_day(
        &self,
        account: &Account,
    ) -> crate::runtime::Result<()> {
        let now = account.clock.shanghai();
        if !self.current(&now.format("%Y%m%d").to_string())
            || account.plugin.manifest["daily_limits"] == true
                && self.limits_day != crate::runtime::schedule::trading_day(now)?
        {
            return Err(crate::runtime::Error::invalid(
                "合约资料或涨跌停价已过期，请重新生成计划",
            ));
        }
        Ok(())
    }

    pub(in crate::runtime) fn bounds(&self, market: bool, opening: bool) -> Bounds {
        let positive = |n: Option<i32>| n.filter(|v| *v > 0).map(|v| v as u64);
        let (min, max, open_min, open_max) = if market {
            (
                self.min_market,
                self.max_market,
                self.open_min_market,
                self.open_max_market,
            )
        } else {
            (
                self.min_limit,
                self.max_limit,
                self.open_min_limit,
                self.open_max_limit,
            )
        };
        let extra = |n| positive(n).filter(|_| opening);
        (
            positive(min).into_iter().chain(extra(open_min)).max(),
            positive(max).into_iter().chain(extra(open_max)).min(),
        )
    }
}

// 同一份合约资料生成拆单规则，临发时按实际委托类型复核。
#[derive(Clone, Default)]
pub(in crate::runtime) struct OrderTerms {
    pub tick: Option<f64>,
    pub conversion: Option<Box<Conversion>>,
    pub instrument: Option<Instrument>,
    pub cap: Option<u64>,
}

impl OrderTerms {
    pub(in crate::runtime) fn validate(
        &self,
        account: &Account,
        sub: &axile_accounting::engine::Submission,
    ) -> crate::runtime::Result<()> {
        let cap = self.cap;
        let Some(row) = &self.instrument else {
            return Ok(());
        };
        row.check_trading_day(account)?;
        let (min, max) = row.bounds(sub.market, sub.offset == "open");
        trace!(sub.quantity, sub.market, min, max, cap);
        let quantity = sub.quantity;
        if quantity <= 0. || quantity.fract() != 0. {
            return Err(crate::runtime::Error::invalid("委托数量必须为正整数手"));
        }
        let lots = quantity as u64;
        let (min, max) = volume_bounds((min, max), cap)?;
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
}

#[derive(serde::Deserialize)]
struct SessionRule {
    #[serde(flatten)]
    instrument: InstrumentRules,
    min_reduce_quantity: Option<f64>,
    max_quantity: Option<f64>,
    market_quantity_step: Option<f64>,
    market_min_quantity: Option<f64>,
    market_max_quantity: Option<f64>,
    tradable: Option<bool>,
    #[serde(default)]
    reduce_only: bool,
}

impl SessionRule {
    fn lots(&self, market: bool) -> axile_accounting::engine::OrderLots {
        let market = market && self.market_quantity_step.is_some();
        let (step, min, max) = if market {
            (
                self.market_quantity_step,
                self.market_min_quantity,
                self.market_max_quantity,
            )
        } else {
            (
                self.instrument.quantity_step,
                self.instrument.min_quantity,
                self.max_quantity,
            )
        };
        axile_accounting::engine::OrderLots {
            step: step.unwrap_or_default(),
            minimum: QuantityMinimum {
                standard: min,
                reduce: self
                    .min_reduce_quantity
                    .filter(|v| *v >= step.unwrap_or_default()),
                reduce_step: None,
            },
            max,
        }
    }
}

pub struct Pricing<'a> {
    account: &'a Account,
    assets: &'a Header,
    checks: Validation,
    pub(in crate::runtime) contracts: Contracts<'a>,
}

// 合约资料按本批实际需要的标的读取。读取交易限制不依赖资产、目标或报价。
pub(in crate::runtime) struct Contracts<'a> {
    kind: &'a str,
    signal: bool,
    securities: HashMap<String, axile_storage::instrument_catalog::securities::Security>,
    star_board: Option<u32>,
    session: HashMap<String, SessionRule>,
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
            QuantityMinimum::default(),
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
            QuantityMinimum::default(),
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
        let row = funds.6.get(asset).ok_or_else(|| {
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
        Some((q.clone(), b.clone(), funds.7)),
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

impl<'a> Contracts<'a> {
    pub(in crate::runtime) fn load<'s>(
        account: &'a Account,
        symbols: impl Iterator<Item = &'s str>,
    ) -> crate::runtime::Result<Self> {
        let signal = account.plugin.manifest["signal"] == true;
        let kind = account.instrument_kind();
        let mut session = HashMap::new();
        let mut securities = HashMap::new();
        let mut star_board = None;
        if kind == "stock" {
            let mut names: Vec<_> = symbols.map(str::to_owned).collect();
            // 掘金不同版本的板块编号未固定，使用同一资料源里的代表证券校对。
            names.extend(["688001.SH".to_owned(), "600000.SH".to_owned()]);
            if signal {
                securities =
                    axile_storage::instrument_catalog::securities::lookup(&account.path, &names)
                        .map_err(|e| crate::runtime::Error::invalid(e.to_string()))?;
            } else if names.len() > 2 {
                names.sort_unstable();
                names.dedup();
                let rows: Vec<axile_storage::instrument_catalog::securities::Security> = account
                    .broker()?
                    .query_json("securities", json!({"symbols":names}))?;
                for row in rows {
                    if securities.insert(row.symbol.clone(), row).is_some() {
                        return Err(crate::runtime::Error::invalid("柜台返回重复证券资料"));
                    }
                }
                securities.retain(|_, row| row.valid());
            }
            star_board = securities
                .get("688001.SH")
                .filter(|star| {
                    star.board != 0
                        && securities
                            .get("600000.SH")
                            .is_some_and(|main| main.board != star.board)
                })
                .map(|s| s.board);
        } else if kind == "linear" || kind == "spot" || (signal && kind == "futures") {
            let requested: Vec<_> = symbols.collect();
            if !requested.is_empty() {
                session = account
                    .broker()?
                    .query_json("instrument_rules", json!(requested))?;
            }
        }
        Ok(Self {
            securities,
            star_board,
            kind,
            signal,
            session,
        })
    }

    pub(in crate::runtime) fn reduce_only(&self, symbol: &str) -> bool {
        self.session.get(symbol).is_some_and(|r| r.reduce_only)
    }

    pub(in crate::runtime) fn exit(
        &self,
        symbol: &str,
        instrument: Option<&Instrument>,
        known_tick: Option<f64>,
    ) -> crate::runtime::Result<CloseRules> {
        use crate::runtime::Error;
        let tick = instrument
            .map(|r| r.tick)
            .or_else(|| self.securities.get(symbol).map(|r| r.price_tick))
            .or_else(|| self.session.get(symbol)?.instrument.tick)
            .or(known_tick)
            .filter(|n| n.is_finite() && *n > 0.)
            .ok_or_else(|| Error::invalid("缺少保护最小价位"))?;
        if known_tick.is_some_and(|n| !n.is_finite() || (tick - n).abs() > 1e-9) {
            return Err(Error::invalid("保护最小价位与当前合约规格不一致"));
        }
        let lots = |step, reduce, max| OrderLots {
            step,
            minimum: QuantityMinimum {
                reduce: Some(reduce),
                ..Default::default()
            },
            max,
        };
        let rules = if crate::instrument::is_domestic_future(self.kind) {
            let (min, max) = instrument
                .map(|r| r.bounds(false, false))
                .unwrap_or_default();
            CloseRules {
                tick,
                lots: lots(1., min.unwrap_or(1) as f64, max.map(|n| n as f64)),
                trade_n: 0,
                split: instrument
                    .is_some_and(|r| crate::futures_close::split_positions(&r.exchange)),
            }
        } else if let Some((min, step)) = self.stock_lot(symbol) {
            CloseRules {
                tick,
                lots: lots(step.into(), min.into(), None),
                trade_n: self.securities[symbol].trade_n,
                split: false,
            }
        } else {
            let row = self
                .session
                .get(symbol)
                .ok_or_else(|| Error::invalid("缺少退出交易规则"))?;
            CloseRules {
                tick,
                lots: row.lots(false),
                trade_n: 0,
                split: false,
            }
        };
        Ok(rules)
    }

    pub(in crate::runtime) fn order_rules(
        &self,
        symbol: &str,
        model: &str,
        terms: &OrderTerms,
        policy: &FuturesClosePolicy,
    ) -> crate::runtime::Result<Rules> {
        let mut rules = Rules {
            stock: self.kind == "stock",
            stock_lot: self.stock_lot(symbol),
            lots: self.order_lots(symbol),
            offset: model == "offset",
            dual: model == "position_side",
            tick: terms.tick,
            ..Rules::default()
        };
        if rules.offset {
            let row = terms
                .instrument
                .as_ref()
                .ok_or_else(|| crate::runtime::Error::invalid(format!("缺少合约资料: {symbol}")))?;
            rules.close = Some(policy.resolve(symbol, &row.exchange));
            rules.limit = row.bounds(false, false);
            rules.market = row.bounds(true, false);
            rules.open_limit = row.bounds(false, true);
            rules.open_market = row.bounds(true, true);
        }
        rules.limit = volume_bounds(rules.limit, terms.cap)?;
        rules.market = volume_bounds(rules.market, terms.cap)?;

        Ok(rules)
    }

    fn order_lots(&self, symbol: &str) -> Option<[axile_accounting::engine::OrderLots; 2]> {
        let row = self.session.get(symbol)?;
        (self.kind == "linear"
            && (row.market_quantity_step.is_some() || row.max_quantity.is_some()))
        .then(|| [row.lots(false), row.lots(true)])
    }

    fn stock_lot(&self, symbol: &str) -> Option<(u32, u32)> {
        let row = self.securities.get(symbol)?;
        Some(match row.sec_type1 {
            8 => (10, 10),
            1 if symbol.ends_with(".BJ") => (100, 1),
            1 if symbol.ends_with(".SH")
                && self.star_board.map_or_else(
                    || symbol.starts_with("688") || symbol.starts_with("689"),
                    |board| row.board == board,
                ) =>
            {
                (200, 1)
            }
            _ => (100, 100),
        })
    }
}

impl<'a> Pricing<'a> {
    pub fn new<'s>(
        account: &'a Account,
        assets: &'a Header,
        symbols: impl Iterator<Item = (&'s str, f64)>,
        quotes: &Quotes,
    ) -> crate::runtime::Result<Self> {
        let stock = account.instrument_kind() == "stock";
        // 缺行情的品种逐项拒绝，不让模拟合约再次查询或中断整批。
        let requested = symbols.filter_map(|(symbol, weight)| {
            (stock || weight == 0. || quotes.contains_key(symbol)).then_some(symbol)
        });
        Self::for_symbols(account, assets, requested)
    }

    pub(in crate::runtime) fn for_symbols<'s>(
        account: &'a Account,
        assets: &'a Header,
        requested: impl Iterator<Item = &'s str>,
    ) -> crate::runtime::Result<Self> {
        Ok(Self {
            account,
            assets,
            contracts: Contracts::load(account, requested)?,
            checks: Validation::new(account),
        })
    }

    fn reference(
        &self,
        symbol: &str,
        quote: Option<&PriceData>,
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

    pub fn price(
        &self,
        symbol: &str,
        weight: f64,
        rule: &Value,
        instrument: Option<&Instrument>,
        quote: Option<&PriceData>,
        fixed: Option<f64>,
        algorithm: &Value,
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
                row.specification(self.contracts.kind, rule, price)?,
                None,
                Some(row.tick),
            ));
        }
        if self.contracts.kind == "stock" {
            let (stock, tick) = if self.contracts.signal {
                (
                    Stock::Local,
                    quote
                        .and_then(|q| q.price_tick)
                        .filter(|t| *t != 0.)
                        .or(Some(0.01)),
                )
            } else {
                (Stock::Gm, None)
            };
            let mut spec = stock.specification(symbol, rule, price)?;
            if let Some((_, step)) = self.contracts.stock_lot(symbol) {
                if !self.contracts.signal && rule.get("一手数量").is_some() {
                    let configured = rule["一手数量"].as_u64().unwrap_or(0);
                    if configured == 0 || configured % u64::from(step) != 0 {
                        return Err(crate::runtime::Error::invalid(format!(
                            "{symbol} 一手数量不符合柜台交易单位"
                        )));
                    }
                } else {
                    spec.4 = Some(f64::from(step));
                }
            } else if !self.contracts.signal {
                return Ok(rejected(
                    mode(rule),
                    weight,
                    self.assets.0,
                    "COMMON.SIZING.MISSING_SECURITY",
                    Some("柜台缺少有效证券资料或最小价位，无法安全定量和报价"),
                ));
            } else if matches!(spec.0.as_str(), "stock") {
                return Err(crate::runtime::Error::invalid(format!(
                    "{symbol} 缺少证券资料，请在高级设置中下载"
                )));
            }
            let tick = self
                .contracts
                .securities
                .get(symbol)
                .map(|r| r.price_tick)
                .or(tick);
            return Ok(Price::Ready(spec, None, tick));
        }
        let rule_set = self
            .contracts
            .session
            .get(symbol)
            .ok_or_else(|| crate::runtime::Error::invalid(format!("缺少合约资料: {symbol}")))?;
        let row = &rule_set.instrument;
        let notional = if weight == 0. { None } else { row.min_notional };
        if self.contracts.kind == "linear" {
            if rule_set.tradable == Some(false) {
                return Ok(rejected(
                    mode(rule),
                    weight,
                    self.assets.0,
                    "COMMON.SIZING.NOT_TRADABLE",
                    Some("合约当前不可交易"),
                ));
            }
            let market = |key: &str| {
                algorithm["method"] == "SINGLE-MAKER" && algorithm["params"][key] == "MARKET"
            };
            let open = rule_set.lots(market("open_order_type"));
            let close = rule_set.lots(market("close_order_type"));
            let step = open.step;
            if step <= 0. || close.step <= 0. {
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
                self.contracts.kind.into(),
                mode(rule).into(),
                converted,
                row.multiplier,
                Some(step),
                None,
                QuantityMinimum {
                    standard: open.minimum.standard,
                    reduce: close.minimum.reduce.or(close.minimum.standard),
                    reduce_step: Some(close.step),
                },
                notional,
                Some(price),
            );
            if rule_set.reduce_only && weight != 0. {
                let blocked = self.account.ledger.read(|book| {
                    book.planning(std::iter::once(symbol))
                        .blocked_opening(symbol, weight, &spec)
                })?;
                if let Some(size) = blocked {
                    return Ok(Price::Rejected(size, Some("账户在该合约的开仓额度为零")));
                }
            }
            return Ok(Price::Ready(spec, Some(Box::new(evidence)), row.tick));
        }
        // 本地线性合约已由柜台把折算率纳入乘数，沿用线性合约的开平仓定量。
        if self.contracts.signal && self.contracts.kind == "spot" {
            let lots = rule_set.lots(false);
            if lots.step <= 0. {
                return Ok(rejected(
                    mode(rule),
                    weight,
                    self.assets.0,
                    "MISSING_QUANTITY_STEP",
                    None,
                ));
            }
            if mode(rule) == "quantity" && weight != 0. {
                let aligned = axile_accounting::sizing::quantize(weight, lots.step)?;
                if (weight - aligned).abs() > lots.step * 1e-9 {
                    return Ok(rejected(
                        mode(rule),
                        weight,
                        self.assets.0,
                        "COMMON.SIZING.INVALID_QUANTITY_STEP",
                        Some("显式目标数量不符合合约步长"),
                    ));
                }
            }
            let spec = (
                "linear".into(),
                mode(rule).into(),
                price,
                row.multiplier,
                Some(lots.step),
                None,
                lots.minimum,
                notional,
                None,
            );
            return Ok(Price::Ready(spec, None, row.tick));
        }
        let (step, precision) = if self.contracts.signal {
            (row.quantity_step, None)
        } else {
            (
                Some(rule["最小交易单位"].as_f64().unwrap_or(1.)),
                precision(rule)?,
            )
        };
        let spec = (
            self.contracts.kind.into(),
            mode(rule).into(),
            price,
            row.multiplier,
            step,
            precision,
            QuantityMinimum::default(),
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
