//! 执行目标、品种交易窗口和委托限制在同一轮计划上冻结。
#[cfg(feature = "python")]
use super::algorithm::ResolvedAlgorithm;
use super::{
    driver::{AlgorithmState, Run},
    pricing::{self, Price},
};
use crate::runtime::clock::Local;
use crate::runtime::Error;
use axile_accounting::engine::{self, Plan, Rules};
use axile_accounting::market::{MarketSession, ProductSession};
#[cfg(feature = "python")]
use axile_storage::python::json_to_py;
#[cfg(feature = "python")]
use pyo3::{
    exceptions::{PyTypeError, PyValueError},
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
    pub stock_session: Option<Py<super::context::StockSession>>,
}

pub(crate) fn deadlines(
    market: &MarketSession,
    now: Local,
    symbols: Vec<String>,
) -> Result<engine::Deadlines, String> {
    let mut allowed = HashMap::new();
    for symbol in symbols {
        if let ProductSession::Open(end) = market.product_session(&symbol, now)? {
            allowed.insert(symbol, end);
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
    let plan = engine::Targets::from((
        current,
        Vec::new(),
        HashSet::new(),
        forbidden_symbols.into_iter().collect(),
        risk_symbols.into_iter().collect(),
        crate::instrument::domestic(broker_type),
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
    held: HashSet<String>,
    facts: &serde_json::Value,
    clearing: bool,
    futures: bool,
    market: &MarketSession,
    now: Local,
) -> crate::runtime::Result<PreparedExecution> {
    let mut targets = targets(facts, futures, codes(facts, "portfolio_closed_symbols"))?;
    let rows = targets.candidates(&held, |_| true);
    let symbols = rows.iter().filter(|r| !r.3).map(|r| r.0.clone()).collect();
    let deadlines =
        Arc::new(deadlines(market, now, symbols).map_err(crate::runtime::Error::invalid)?);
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
    let close = "2026-12-19T02:30:00+08:00"
        .parse::<Local>()
        .unwrap()
        .timestamp();
    let schedule = axile_accounting::market::MarketSchedule::CnFutures;
    let market = schedule.market_session(now, &schedule.windows(|_| false));
    let plan = prepare_plan(
        HashSet::from(["IF2609".into()]),
        &facts,
        false,
        true,
        &market,
        now,
    )
    .unwrap();
    assert_eq!(plan.start.targets.closed_symbols(), ["IF2609"]);
    assert!(!allows(&plan.deadlines, "IF2609", now.timestamp() as f64));
    assert!(allows(&plan.deadlines, "au2612", (close - 1) as f64));
    assert!(!allows(&plan.deadlines, "au2612", close as f64));
}

pub(crate) type ErrorRow = (String, String, bool, Option<f64>);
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

pub(crate) fn failure((code, message, blocked, retry_after): ErrorRow) -> engine::Failure {
    engine::Failure {
        code,
        message,
        blocked,
        retry_after,
    }
}

pub(super) fn algorithm<'a>(run: &'a Run, symbol: &str) -> crate::runtime::Result<&'a Value> {
    let inputs = &run.inputs;
    let products = &inputs.product_algorithms;
    let selected = if run.broker.account()?.uses_catalog()
        && products.as_object().is_some_and(|items| !items.is_empty())
    {
        let key = engine::futures_scope(symbol)
            .filter(|name| !name.contains('_'))
            .ok_or_else(|| {
                Error::invalid(format!(
                    "无法识别 {symbol} 的算法品种，已阻止使用账户默认算法"
                ))
            })?;
        products.get(key)
    } else {
        products.get(symbol)
    };
    Ok(selected.unwrap_or(&inputs.algorithm))
}

// 重规划沿用本轮首次解析的配置。插件校验期间不持有锁。
#[cfg(feature = "python")]
fn resolve_algorithm(
    run: &Run,
    config: &Value,
    name: &str,
    model: &Bound<'_, PyAny>,
) -> PyResult<Arc<ResolvedAlgorithm>> {
    if let Some(algorithm) = run.algorithms.lock().unwrap().get(config) {
        return Ok(algorithm.clone());
    }
    let py = model.py();
    let meta = py.import("axile.algorithms.core.base")?.call_method1(
        "resolve_algorithm_metadata",
        (name, &run.session.identity.broker_type, model),
    )?;
    let params = meta
        .call_method1("parse_params", (json_to_py(py, &config["params"])?,))
        .map_err(|err| {
            if err.is_instance_of::<PyValueError>(py) || err.is_instance_of::<PyTypeError>(py) {
                if let Ok(exc) = py.import("axile.shared.request").and_then(|m| {
                    m.call_method1(
                        "AlgorithmParamsError",
                        (format!("算法 '{name}' 的参数非法"),),
                    )
                }) {
                    let error = PyErr::from_value(exc);
                    error.set_cause(py, Some(err));
                    return error;
                }
            }
            err
        })?;
    let algorithm = Arc::new(ResolvedAlgorithm {
        function: meta.getattr("func")?.unbind(),
        params: params.unbind(),
        option_exercise: meta.getattr("option_exercise")?.extract()?,
    });
    run.algorithms
        .lock()
        .unwrap()
        .insert(config.clone(), algorithm.clone());
    Ok(algorithm)
}

pub(super) fn plan(run: &Run, cmd: &engine::Command) -> crate::runtime::Result<engine::Reply> {
    let broker = &run.broker;
    let state = broker.state()?;
    let model = state["parameter_model"]
        .as_str()
        .ok_or_else(|| Error::invalid("交易接口缺少委托参数模型"))?;
    let offset = model == "offset";
    let dual = model == "position_side";
    let inputs = &run.inputs;
    let header = run.snapshot.lock().unwrap().0 .0.clone();
    let account = broker.account()?;
    let candidates = cmd.planning_inputs(inputs.quantity && offset);
    let keys = candidates
        .iter()
        .map(|row| row.0.to_owned())
        .collect::<Vec<_>>();
    let mut instruments = broker.specs(&keys)?;
    let mut facts = HashMap::new();
    let mut rows = Vec::new();
    for (symbol, weight, probe) in candidates {
        let rule = pricing::rules(inputs.trade_rules.get(symbol), inputs.quantity);
        let instrument = instruments.remove(symbol);
        let spec = if probe {
            let row = instrument
                .as_ref()
                .ok_or_else(|| Error::invalid(format!("缺少合约资料: {symbol}")))?;
            Some(row.specification(account.instrument_kind(), &rule, 0.)?)
        } else {
            None
        };
        facts.insert(
            symbol.to_owned(),
            (rule["sizing_mode"].as_str().map(str::to_owned), spec),
        );
        rows.push((symbol, weight, rule, instrument));
    }
    let (blocking, refs, unchanged) = cmd.quote_requests(&run.engine.ledger.lock(), facts)?;
    let mut quotes = broker.prices(
        &blocking.iter().map(String::as_str).collect::<Vec<_>>(),
        false,
    )?;
    let mut references =
        broker.prices(&refs.iter().map(String::as_str).collect::<Vec<_>>(), true)?;
    let pricing =
        pricing::Pricing::new(&account, &header, rows.iter().map(|r| (r.0, r.1)), &quotes)?;
    let mut plans = Vec::new();
    let mut errors = Vec::new();
    for (symbol, weight, rule, instrument) in rows {
        let quote = quotes.remove(symbol).flatten();
        let reference = references.remove(symbol).flatten();
        let fixed = unchanged
            .contains(symbol)
            .then(|| reference.as_ref().map_or(0., |q| q.reference_price()));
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
                    super::output::sizing_reason(&account.broker_type, row.values.8).into_owned(),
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
                    #[cfg(feature = "python")]
                    memory: Python::attach(|py| PyDict::new(py).unbind()),
                    initial: None,
                    reference: None,
                    conversion: None,
                    rejection: None,
                    #[cfg(feature = "python")]
                    algorithm: None,
                    option: None,
                    tick: None,
                    instrument: None,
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
        let resolved = Python::attach(|py| {
            let model = py
                .import("axile.shared.order_param_model")?
                .getattr("OrderParamModel")?
                .call1((model,))?;
            resolve_algorithm(run, config, name, &model)
        })?;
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
