//! 执行目标、品种交易窗口和委托限制在同一轮计划上冻结。
use super::{
    algorithm::{AlgorithmState, ResolvedAlgorithm},
    driver::Run,
    pricing::{self, Price},
};
use axile_accounting::engine::{self, Plan, Rules};
use axile_storage::python::json_to_py;
use pyo3::{
    exceptions::{PyTypeError, PyValueError},
    prelude::*,
    types::{PyBool, PyDict, PyTuple},
};
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};
pub(crate) type Market = (String, bool, i64, u16, Option<i64>);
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
    pub stock_session: Option<Py<super::context::StockSession>>,
}

pub(crate) fn deadlines(market: Market, symbols: Vec<String>) -> Result<engine::Deadlines, String> {
    let (session, open, midnight, now, end) = market;
    if !open {
        return Ok(HashMap::new());
    }
    if session != "cn_futures" {
        return Ok(symbols.into_iter().map(|s| (s, end)).collect());
    }
    let mut allowed = HashMap::new();
    for symbol in symbols {
        let unknown = || format!("{symbol} 未配置合约交易时段");
        // 风控范围可以写品种代码，报单窗口只接受带月份的合约。
        axile_accounting::futures::contract_prefix(&symbol).ok_or_else(unknown)?;
        let (_, _, windows) =
            axile_accounting::china_futures::scope(&symbol).ok_or_else(unknown)?;
        if let Some(stop) = windows
            .iter()
            .find_map(|&(start, end)| engine::session_end(start, end, now))
        {
            let close = midnight + i64::from(stop) * 60;
            allowed.insert(symbol, Some(close));
        }
    }
    Ok(allowed)
}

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
        let weight = value.as_f64().ok_or_else(|| crate::runtime::Error::invalid("目标数量无效"))?;
        current.push((symbol.clone(), weight));
    }
    Ok(engine::Targets::from((
        current,
        facts["last_target"].as_object().unwrap().keys().cloned().collect(),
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
    market: Market,
) -> crate::runtime::Result<PreparedExecution> {
    let mut targets = targets(facts, futures, codes(facts, "portfolio_closed_symbols"))?;
    let rows = targets.candidates(&held, |_| true);
    let symbols = rows.iter().filter(|r| !r.3).map(|r| r.0.clone()).collect();
    let deadlines = Arc::new(deadlines(market, symbols).map_err(crate::runtime::Error::invalid)?);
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
    let midnight = 86400;
    let close = midnight + 95400;
    let market = ("cn_futures".into(), true, midnight, 22 * 60, Some(close));
    let plan = prepare_plan(HashSet::from(["IF2609".into()]), &facts, false, true, market).unwrap();
    assert_eq!(plan.start.targets.closed_symbols(), ["IF2609"]);
    assert!(!allows(&plan.deadlines, "IF2609", (midnight + 22 * 3600) as f64));
    assert!(allows(&plan.deadlines, "au2612", (close - 1) as f64));
    assert!(!allows(&plan.deadlines, "au2612", close as f64));
}

pub(crate) type ErrorRow = (String, String, bool, Option<f64>);
pub(crate) type Bounds = (Option<u64>, Option<u64>);
pub(crate) fn volume_bounds(bounds: Bounds, cap: Option<u64>) -> Result<Bounds,String> {
    let (min, max) = bounds;
    let max = max.into_iter().chain(cap).min();
    if let (Some(low), Some(high)) = (min, max) {
        if low > high {
            return Err(format!(
                "有效数量限制冲突: 最小 {low} > 最大 {high}"
            ));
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

pub(super) fn algorithm<'a>(py: Python<'_>, run: &'a Run, symbol: &str) -> PyResult<&'a Value> {
    let inputs = &run.inputs;
    let product: Option<String> = if inputs
        .product_algorithms
        .as_object()
        .is_some_and(|items| !items.is_empty())
    {
        let kind = &run.session.identity.broker_type;
        Some(if crate::instrument::domestic(kind) {
            engine::futures_scope(symbol).filter(|name| !name.contains('_'))
                .ok_or_else(|| PyValueError::new_err(format!("无法识别 {symbol} 的算法品种，已阻止使用账户默认算法")))?
        } else {
            py.import("axile.brokers.algorithm_scopes")?
                .call_method1("product_key", (kind, symbol))?.extract()?
        })
    } else {
        None
    };
    Ok(product
        .and_then(|code| inputs.product_algorithms.get(&code))
        .unwrap_or(&inputs.algorithm))
}

// 重规划沿用本轮首次解析的配置。插件校验期间不持有锁。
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
    run.algorithms.lock().unwrap().insert(config.clone(), algorithm.clone());
    Ok(algorithm)
}

pub(super) fn plan(py: Python<'_>, run: &Run, cmd: &engine::Command) -> PyResult<engine::Reply> {
    let owner = run.owner.bind(py);
    let broker = owner.getattr("broker")?;
    let model = broker.getattr("parameter_model")?;
    let offset = model.eq("offset")?;
    let dual = model.eq("position_side")?;
    let inputs = &run.inputs;
    let assets = run.snapshot.lock().unwrap().clone_ref(py);
    let pricing = pricing::Pricing::new(owner, assets.bind(py).as_any())?;
    let candidates = cmd.planning_inputs(inputs.quantity && offset);
    let mut instruments = run.catalog.prepare(py, candidates.iter().map(|row| row.0))?;
    let mut facts = HashMap::new();
    let mut rows = Vec::new();
    for (symbol, weight, probe) in candidates {
        let rule = pricing::rules(inputs.trade_rules.get(symbol), inputs.quantity);
        let instrument = instruments.remove(symbol);
        let spec = if probe {
            match pricing.price(symbol, weight, &rule, instrument.as_ref(), None, Some(0.))? {
                Price::Ready(spec, _) => Some(spec),
                Price::Rejected(..) => None,
            }
        } else {
            None
        };
        facts.insert(symbol.to_owned(), (rule["sizing_mode"].as_str().map(str::to_owned), spec));
        rows.push((symbol, weight, rule, instrument));
    }
    let (blocking, refs, unchanged) = cmd
        .quote_requests(&run.engine.ledger.lock(), facts)
        .map_err(super::ledger::error)?;
    let (quotes, references): (Bound<'_, PyDict>, Bound<'_, PyDict>) = broker
        .call_method1("planning_quotes", (blocking, PyTuple::new(py, refs)?))?
        .extract()?;
    let mut plans = Vec::new();
    let mut errors = Vec::new();
    for (symbol, weight, rule, instrument) in rows {
        let quote = pricing::quote(&quotes, symbol)?;
        let reference = pricing::quote(&references, symbol)?;
        let fixed = unchanged
            .contains(symbol)
            .then(|| reference.as_ref().map_or(0., |q| q.get().reference_price()));
        let priced = pricing.price(
            symbol,
            weight,
            &rule,
            instrument.as_ref(),
            quote.as_ref(),
            fixed,
        )?;
        let config = algorithm(py, run, symbol)?;
        let name = config["method"]
            .as_str()
            .ok_or_else(|| PyValueError::new_err("缺少算法名称"))?;
        let (spec, conversion, rejection) = match priced {
            Price::Ready(spec, converted) => (Some(spec),
                converted.map(|p| p.getattr("conversion").map(Bound::unbind)).transpose()?, None),
            Price::Rejected(row, issue) => {
                errors.push(engine::pricing_rejection((
                    symbol.into(), row.getattr("reason_code")?.extract()?,
                    row.getattr("sizing_mode")?.extract()?, issue,
                )));
                (None, None, Some(row.unbind()))
            }
        };
        let tick_quote = quote
            .as_ref()
            .or(reference.as_ref())
            .map(|q| q.clone_ref(py));
        {
            let mut strategies = run.strategies.lock().unwrap();
            let strategy = strategies.entry(symbol.into()).or_insert_with(|| AlgorithmState {
                name: name.into(),
                memory: PyDict::new(py).unbind(),
                initial: None,
                reference: None,
                conversion: None,
                rejection: None,
                algorithm: None,
                tick: None,
                instrument: None,
            });
            if spec.is_some() || (strategy.algorithm.is_none() && quote.is_some()) {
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
        let resolved = resolve_algorithm(run, config, name, &model)?;
        let mut rules = Rules {
            offset,
            dual,
            ..Rules::default()
        };
        if offset {
            let row = instrument.as_ref().ok_or_else(|| {
                PyValueError::new_err(format!("缺少合约资料: {symbol}"))
            })?;
            rules.tick = Some(row.tick);
            rules.close = Some(inputs.futures_close_policy.resolve(symbol, &row.exchange));
            rules.limit = row.bounds(false);
            rules.market = row.bounds(true);
        } else if run.session.identity.broker_type == "gm" {
            rules.tick = crate::gm::gm_tick_size(symbol);
        } else {
            rules.tick = broker
                .call_method1("tick_size", (symbol, tick_quote))?
                .extract()?;
        }
        rules.limit = volume_bounds(rules.limit, cap).map_err(PyValueError::new_err)?;
        rules.market = volume_bounds(rules.market, cap).map_err(PyValueError::new_err)?;
        let option = resolved.option_exercise;
        {
            let mut strategies = run.strategies.lock().unwrap();
            let strategy = strategies.get_mut(symbol).unwrap();
            strategy.tick = rules.tick;
            strategy.instrument = instrument.map(|row| (row, cap));
            strategy.algorithm = Some(resolved);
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
