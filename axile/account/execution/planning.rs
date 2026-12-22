//! 执行目标、品种交易窗口和委托限制在同一轮计划上冻结。
use super::{
    driver::{AlgorithmState, Run},
    pricing::{self, Price},
};
use crate::runtime::{broker::QuoteUse, clock::Local, Error};
use axile_accounting::engine::{self, Candidate, Plan, Rules};
use axile_accounting::market::{MarketSession, ProductSession};
#[cfg(feature = "python")]
use pyo3::{
    exceptions::PyValueError,
    prelude::*,
    types::{PyBool, PyDict},
};
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

pub(super) struct PreparedExecution {
    pub start: engine::Start,
    pub deadlines: Arc<engine::Deadlines>,
    pub all_closed: bool,
}

pub(super) fn allows(deadlines: &engine::Deadlines, symbol: &str, now: f64) -> bool {
    deadlines
        .get(symbol)
        .is_some_and(|end| end.is_none_or(|t| now < t as f64))
}

pub(super) struct Inputs {
    pub trigger: String,
    pub account_id: i64,
    pub deadlines: Arc<engine::Deadlines>,
    pub quantity: bool,
    pub algorithm: Value,
    pub product_algorithms: Value,
    pub trade_rules: Value,
    pub futures_close_policy: crate::futures_close::FuturesClosePolicy,
    #[cfg(feature = "python")]
    pub stock_session: Option<super::context::StockSession>,
}

pub(in crate::runtime) fn tradable(
    rows: &[Candidate],
) -> impl Iterator<Item = (&str, f64)> + Clone {
    rows.iter()
        .filter(|(_, _, _, closed)| !closed)
        .map(|(symbol, weight, ..)| (symbol.as_str(), *weight))
}

pub(in crate::runtime) fn apply_session(
    market: &MarketSession,
    now: Local,
    rows: &mut [Candidate],
) -> crate::runtime::Result<engine::Deadlines> {
    let mut allowed = HashMap::new();
    for (symbol, _, _, closed) in rows {
        if *closed {
            continue;
        }
        match market
            .product_session(symbol, now)
            .map_err(Error::invalid)?
        {
            ProductSession::Open(end) => {
                allowed.insert(symbol.clone(), end);
            }
            ProductSession::Closed => *closed = true,
        }
    }
    Ok(allowed)
}

#[cfg(feature = "python")]
#[pyfunction]
#[pyo3(signature=(target,held,forbidden_symbols,risk_symbols,broker_type=""))]
pub(crate) fn position_targets<'py>(
    py: Python<'py>,
    target: Option<&Bound<'py, PyDict>>,
    held: HashSet<String>,
    forbidden_symbols: Vec<String>,
    risk_symbols: Vec<String>,
    broker_type: &str,
) -> PyResult<Bound<'py, PyDict>> {
    let mut current = Vec::new();
    if let Some(target) = target {
        for (symbol, value) in target.iter() {
            let weight = value
                .extract::<f64>()
                .ok()
                .filter(|n| n.is_finite() && !value.is_instance_of::<PyBool>())
                .ok_or_else(|| PyValueError::new_err("目标数量无效"))?;
            current.push((symbol.extract()?, weight));
        }
    }
    let futures = forbidden_symbols
        .iter()
        .chain(&risk_symbols)
        .any(|s| s.contains('.'))
        && py.detach(|| crate::broker_registry::product_controls(broker_type))?;
    let plan = engine::Targets::from((
        current,
        Vec::new(),
        HashSet::new(),
        forbidden_symbols.into_iter().collect(),
        risk_symbols.into_iter().collect(),
        futures,
    ));
    let result = PyDict::new(py);
    for (symbol, weight, ..) in plan.candidates(&held, |_| true) {
        result.set_item(symbol, weight)?;
    }
    Ok(result)
}

pub(in crate::runtime) fn codes(fields: &Value, name: &str) -> HashSet<String> {
    fields[name]
        .as_array()
        .into_iter()
        .flatten()
        .map(|v| v.as_str().unwrap().to_owned())
        .collect()
}

pub(in crate::runtime) fn targets(
    facts: &Value,
    futures: bool,
    closed: HashSet<String>,
) -> crate::runtime::Result<engine::Targets> {
    let mut current = Vec::new();
    for (symbol, value) in facts["curr_target"].as_object().unwrap() {
        let weight = value
            .as_f64()
            .ok_or_else(|| crate::runtime::Error::invalid("目标数量无效"))?;
        current.push((symbol.clone(), weight));
    }
    Ok(engine::Targets::from((
        current,
        facts["last_target"]
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect(),
        closed,
        codes(facts, "forbidden_symbols"),
        codes(facts, "risk_symbols"),
        futures,
    )))
}

pub(super) fn prepare_plan(
    held: &HashSet<String>,
    facts: &serde_json::Value,
    clearing: bool,
    futures: bool,
    market: &MarketSession,
    now: Local,
) -> crate::runtime::Result<PreparedExecution> {
    let mut targets = targets(facts, futures, codes(facts, "portfolio_closed_symbols"))?;
    let mut rows = targets.candidates(held, |_| true);
    let deadlines = Arc::new(apply_session(market, now, &mut rows)?);
    let all_closed = !rows.is_empty() && deadlines.is_empty();
    targets.restrict(deadlines.clone(), rows);
    Ok(PreparedExecution {
        start: engine::Start { targets, clearing },
        deadlines,
        all_closed,
    })
}

#[test]
fn night_plan_excludes_day_only_holdings_and_stops_at_gold_close() {
    let facts = serde_json::json!({
        "curr_target": {"au2612": 1}, "last_target": {},
        "portfolio_closed_symbols": [], "forbidden_symbols": [], "risk_symbols": []
    });
    let now: Local = "2026-12-18T22:00:00+08:00".parse().unwrap();
    let close: Local = "2026-12-19T02:30:00+08:00".parse().unwrap();
    let close = close.timestamp();
    let schedule = axile_accounting::market::MarketSchedule::CnFutures;
    let market = schedule.market_session(now, &schedule.windows(|_| false));
    let held = HashSet::from(["IF2609".into()]);
    let plan = prepare_plan(&held, &facts, false, true, &market, now).unwrap();
    let rows = plan.start.targets.candidates(&held, |_| true);
    assert_eq!(tradable(&rows).collect::<Vec<_>>(), [("au2612", 1.)]);
    assert_eq!(plan.start.targets.closed_symbols(), ["IF2609"]);
    assert!(!allows(&plan.deadlines, "IF2609", now.timestamp() as f64));
    assert!(allows(&plan.deadlines, "au2612", (close - 1) as f64));
    assert!(!allows(&plan.deadlines, "au2612", close as f64));
}

pub(crate) type Bounds = (Option<u64>, Option<u64>);
pub(crate) fn volume_bounds(bounds: Bounds, cap: Option<u64>) -> Result<Bounds, String> {
    let (min, max) = bounds;
    let max = max.into_iter().chain(cap).min();
    if let (Some(low), Some(high)) = (min, max) {
        if low > high {
            return Err(format!("有效数量限制冲突: 最小 {low} > 最大 {high}"));
        }
    }
    Ok((min, max))
}

pub(super) fn algorithm<'a>(run: &'a Run, symbol: &str) -> crate::runtime::Result<&'a Value> {
    let inputs = &run.inputs;
    let products = &inputs.product_algorithms;
    if !products.as_object().is_some_and(|items| !items.is_empty()) {
        return Ok(&inputs.algorithm);
    }
    let account = run.broker.account()?;
    let selected = if account.uses_catalog() {
        let key = engine::futures_scope(symbol)
            .filter(|name| !name.contains('_'))
            .ok_or_else(|| {
                Error::invalid(format!(
                    "无法识别 {symbol} 的算法品种，已阻止使用账户默认算法"
                ))
            })?;
        products.get(key)
    } else if account.plugin.manifest["uppercase_symbols"] == true {
        products.get(symbol.to_ascii_uppercase())
    } else {
        products.get(symbol)
    };
    Ok(selected.unwrap_or(&inputs.algorithm))
}

pub(super) fn plan(run: &Run, targets: &[Candidate]) -> crate::runtime::Result<engine::Reply> {
    let broker = &run.broker;
    let model = broker.state()?.parameter_model;
    let offset = model == "offset";
    let dual = model == "position_side";
    let inputs = &run.inputs;
    let (_, header) = run.engine.ledger.lock().asset_basis(Some(&run.key))?;
    let account = broker.account()?;
    let candidates = tradable(targets);
    let keys: Vec<_> = candidates.clone().map(|(s, _)| s.to_owned()).collect();
    let mut instruments = broker.specs(&keys)?;
    let mut required = Vec::new();
    let mut rows = Vec::new();
    {
        let book = (offset && inputs.quantity).then(|| run.engine.ledger.lock());
        let positions = book
            .as_ref()
            .map(|b| b.planning(keys.iter().map(String::as_str)));
        for (symbol, weight) in candidates.clone() {
            let rule = pricing::rules(inputs.trade_rules.get(symbol), inputs.quantity);
            let unchanged = match &positions {
                Some(pos) if weight != 0. && weight.fract() == 0. => {
                    let instrument = instruments
                        .get(symbol)
                        .ok_or_else(|| Error::invalid(format!("缺少合约资料: {symbol}")))?;
                    let spec = instrument.specification(account.instrument_kind(), &rule, 0.)?;
                    pos.unchanged(symbol, weight, &spec)?
                }
                _ => false,
            };
            // 零目标无需换算。真正需要平仓的品种在执行前统一订阅。
            if weight != 0. && !unchanged {
                required.push(symbol);
            }
            rows.push((symbol, weight, rule, unchanged));
        }
    }
    let mut quotes = broker.request_quotes(&required, QuoteUse::Snapshot, &instruments)?;
    let pricing = pricing::Pricing::new(&account, &header, candidates, &quotes)?;
    let cache = account.quotes.lock().unwrap().clone();
    let mut plans = Vec::new();
    let mut errors = Vec::new();
    for (symbol, weight, rule, unchanged) in rows {
        let instrument = instruments.remove(symbol);
        let quote = quotes.remove(symbol);
        let reference = quote
            .as_ref()
            .map(|q| (q.reference_price(), q.timestamp))
            .or_else(|| {
                cache
                    .last(symbol)
                    .map(|q| (q.reference_price(), q.timestamp))
            });
        let fixed = unchanged.then(|| reference.map_or(0., |r| r.0));
        let priced = pricing.price(
            symbol,
            weight,
            &rule,
            instrument.as_ref(),
            quote.as_ref(),
            fixed,
        )?;
        let config = algorithm(run, symbol)?;
        let name = config["method"]
            .as_str()
            .ok_or_else(|| Error::invalid("缺少算法名称"))?;
        let (spec, conversion, rejection, tick) = match priced {
            Price::Ready(spec, conversion, tick) => (Some(spec), conversion, None, tick),
            Price::Rejected(row, issue) => {
                errors.push(engine::pricing_rejection((
                    symbol.into(),
                    super::output::sizing_reason(account.plugin.id(), row.values.8).into_owned(),
                    row.mode.clone(),
                    issue.map(str::to_owned),
                )));
                (None, None, Some(row), None)
            }
        };
        {
            let mut strategies = run.strategies.lock().unwrap();
            let strategy = strategies
                .entry(symbol.into())
                .or_insert_with(|| AlgorithmState {
                    name: name.into(),
                    ..Default::default()
                });
            if spec.is_some() || (strategy.initial.is_none() && quote.is_some()) {
                strategy.initial = quote;
            }
            strategy.conversion = conversion;
            strategy.rejection = rejection;
            strategy.reference = reference;
        }
        let Some(spec) = spec else { continue };
        let cap = if offset || matches!(spec.0.as_str(), "stock" | "board_lot") {
            pricing::order_cap(&rule["max_single_order_size"])?
        } else {
            None
        };
        #[cfg(feature = "python")]
        let resolved = run.resolve_algorithm(config, name, &model)?;
        let mut rules = Rules {
            offset,
            dual,
            tick,
            ..Rules::default()
        };
        if offset {
            let row = instrument
                .as_ref()
                .ok_or_else(|| Error::invalid(format!("缺少合约资料: {symbol}")))?;
            rules.close = Some(inputs.futures_close_policy.resolve(symbol, &row.exchange));
            rules.limit = row.bounds(false);
            rules.market = row.bounds(true);
        }
        rules.limit = volume_bounds(rules.limit, cap).map_err(Error::invalid)?;
        rules.market = volume_bounds(rules.market, cap).map_err(Error::invalid)?;
        #[cfg(feature = "python")]
        let option = resolved.option_exercise;
        #[cfg(not(feature = "python"))]
        let option = false;
        {
            let mut strategies = run.strategies.lock().unwrap();
            let strategy = strategies.get_mut(symbol).unwrap();
            strategy.tick = rules.tick;
            strategy.instrument = instrument.map(|row| (row, cap));
            #[cfg(feature = "python")]
            {
                strategy.algorithm = Some(resolved);
            }
        }
        plans.push(Plan {
            symbol: symbol.into(),
            pricing: spec,
            option,
            rules,
        });
    }
    Ok(engine::Reply {
        plans: Some(plans),
        rejections: errors,
        ..Default::default()
    })
}
