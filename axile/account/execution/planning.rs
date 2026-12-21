//! 执行目标、品种交易窗口和委托限制在同一轮计划上冻结。
use super::{algorithm::AlgorithmState, driver::Run};
use axile_accounting::engine::{self, Plan, Rules};
use axile_storage::python::json_to_py;
use pyo3::{
    exceptions::{PyTypeError, PyValueError},
    prelude::*,
    types::{PyDict, PyTuple},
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
    pub stock_session: Value,
}

impl Inputs {
    fn rules(&self, symbol: &str) -> Value {
        let mut rule = self
            .trade_rules
            .get(symbol)
            .cloned()
            .unwrap_or_else(|| serde_json::json!({}));
        if self.quantity {
            rule["sizing_mode"] = "quantity".into();
        }
        rule
    }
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
        let local = symbol.rsplit('.').next().unwrap_or_default();
        axile_accounting::futures::contract_prefix(local).ok_or_else(unknown)?;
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
    let (current, held, forbidden, risk, product_controls) = py
        .import("axile.brokers.catalog_execution")?
        .call_method1("position_inputs", (broker_type, target, held, forbidden_symbols, risk_symbols))?
        .extract::<(_, HashSet<String>, _, _, _)>()?;
    let plan = engine::Targets::from((
        current, vec![], HashSet::new(), forbidden, risk, product_controls,
    ));
    let result = PyDict::new(py);
    for (symbol, weight, ..) in plan.candidates(&held, |_| true) {
        result.set_item(symbol, weight)?;
    }
    Ok(result)
}

pub(super) fn prepare_plan(
    held: HashSet<String>,
    facts: &serde_json::Value,
    clearing: bool,
    product_controls: bool,
    market: Market,
) -> crate::runtime::Result<PreparedExecution> {
    let current = facts["curr_target"]
        .as_object()
        .unwrap()
        .iter()
        .map(|(symbol, quantity)| (symbol.clone(), quantity.as_f64().unwrap()))
        .collect();
    let previous = facts["last_target"]
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect();
    let codes = |field: &str| {
        facts[field]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_owned())
            .collect()
    };
    let inputs: engine::Input = (
        current,
        previous,
        codes("portfolio_closed_symbols"),
        codes("forbidden_symbols"),
        codes("risk_symbols"),
        product_controls,
    );
    let mut targets = engine::Targets::from(inputs);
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
    let plan = prepare_plan(HashSet::from(["IF2609".into()]), &facts, false, false, market).unwrap();
    assert_eq!(plan.start.targets.closed_symbols(), ["IF2609"]);
    assert!(!allows(&plan.deadlines, "IF2609", (midnight + 22 * 3600) as f64));
    assert!(allows(&plan.deadlines, "au2612", (close - 1) as f64));
    assert!(!allows(&plan.deadlines, "au2612", close as f64));
}

pub(crate) type ErrorRow = (String, String, bool, Option<f64>);
pub(crate) type Bounds = (Option<u64>, Option<u64>);
pub(crate) type PolicyRow = (String, HashMap<String, String>, String, Vec<String>);
pub(crate) type PlanRow = (
    String,
    axile_accounting::sizing::Specification,
    String,
    bool,
    Option<f64>,
    Bounds,
    Bounds,
    Option<u64>,
    Option<PolicyRow>,
);
#[pyfunction(name = "volume_bounds")]
pub(super) fn py_volume_bounds(bounds: Bounds, cap: Option<u64>) -> PyResult<Bounds> {
    volume_bounds(bounds, cap).map_err(PyValueError::new_err)
}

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

pub(super) fn build_plan(
    (symbol, pricing, model, option, tick, limit, market, cap, policy): PlanRow,
) -> Result<Plan,String> {
    let close = policy.map(|(exchange, overrides, fallback, avoid)| {
        crate::futures_close::policy(&symbol, &exchange, &overrides, fallback, &avoid)
    });
    Ok(Plan {
        symbol,
        pricing,
        option,
        rules: Rules {
            offset: model == "offset",
            dual: model == "position_side",
            tick,
            limit: volume_bounds(limit, cap)?,
            market: volume_bounds(market, cap)?,
            close,
            ..Rules::default()
        },
    })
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
        Some(
            py.import("axile.shared.request")?
                .call_method1("product_key", (&run.session.identity.broker_type, symbol))?
                .extract()?,
        )
    } else {
        None
    };
    Ok(product
        .and_then(|code| inputs.product_algorithms.get(&code))
        .unwrap_or(&inputs.algorithm))
}

pub(super) fn plan(py: Python<'_>, run: &Run, cmd: &engine::Command) -> PyResult<engine::Reply> {
    let owner = run.owner.bind(py);
    let broker = owner.getattr("broker")?;
    let model = broker.getattr("parameter_model")?;
    let offset = model.eq("offset")?;
    let inputs = &run.inputs;
    let assets = run.snapshot.lock().unwrap().clone_ref(py);
    let candidates = cmd.planning_inputs(inputs.quantity && offset);
    let symbols: Vec<_> = candidates.iter().map(|row| row.0).collect();
    broker.call_method1("prepare_trade_symbols", (symbols,))?;
    let pricing = py.import("axile.shared.pricing")?;
    let priced = pricing.getattr("Pricing")?;
    let converted = pricing.getattr("ConvertedPricing")?;
    let mut facts = HashMap::new();
    let mut rows = Vec::new();
    for (symbol, weight, probe) in candidates {
        let rule = json_to_py(py, &inputs.rules(symbol))?.into_bound(py);
        let mut spec = None;
        if probe {
            let sample = pricing
                .call_method1("sizing_inputs", (owner, symbol, weight, 0., &assets, &rule))?;
            if sample.is_instance(&priced)? {
                spec = Some(sample.extract()?);
            }
        }
        facts.insert(
            symbol.to_owned(),
            (rule.call_method1("get", ("sizing_mode",))?.extract()?, spec),
        );
        rows.push((symbol, weight, rule));
    }
    let (blocking, refs, unchanged) = cmd
        .quote_requests(&run.engine.ledger.lock(), facts)
        .map_err(super::ledger::error)?;
    let quotes = broker.call_method1("planning_quotes", (blocking, PyTuple::new(py, refs)?))?;
    let mut plans = Vec::new();
    let mut errors = Vec::new();
    for (symbol, weight, rule) in rows {
        let quote = quotes.get_item(0)?.call_method1("get", (symbol,))?;
        let reference = quotes.get_item(1)?.call_method1("get", (symbol,))?;
        let (spec, issue) = if unchanged.contains(symbol) {
            let price = if reference.is_none() {
                0.
            } else {
                reference.getattr("reference_price")?.extract()?
            };
            let kw = PyDict::new(py);
            kw.set_item("quote", &reference)?;
            (
                pricing.call_method(
                    "sizing_inputs",
                    (owner, symbol, weight, price, &assets, &rule),
                    Some(&kw),
                )?,
                None,
            )
        } else {
            let pair = pricing.call_method1(
                "pricing_with_reason",
                (owner, symbol, weight, &assets, &quote, &rule),
            )?;
            (pair.get_item(0)?, pair.get_item(1)?.extract()?)
        };
        let config = algorithm(py, run, symbol)?;
        let name = config["method"]
            .as_str()
            .ok_or_else(|| PyValueError::new_err("缺少算法名称"))?;
        let accepted = spec.is_instance(&priced)?;
        let conversion = if spec.is_instance(&converted)? {
            Some(spec.getattr("conversion")?.unbind())
        } else {
            None
        };
        let initial = quote.extract()?;
        let reference_tick = reference.extract()?;
        {
            let mut strategies = run.strategies.lock().unwrap();
            let strategy = strategies.entry(symbol.into()).or_insert_with(|| AlgorithmState {
                name: name.into(),
                memory: PyDict::new(py).unbind(),
                initial: None,
                reference: None,
                conversion: None,
                rejection: None,
                function: None,
                params: py.None(),
                rules: py.None(),
                tick: None,
            });
            if accepted || (strategy.function.is_none() && !quote.is_none()) {
                strategy.initial = initial;
            }
            strategy.conversion = conversion;
            strategy.rejection = (!accepted).then(|| spec.clone().unbind());
            strategy.reference = reference_tick;
        }
        if !accepted {
            errors.push(engine::pricing_rejection((
                symbol.into(),
                spec.getattr("reason_code")?.extract()?,
                spec.getattr("sizing_mode")?.extract()?,
                issue,
            )));
            continue;
        }
        let session = &inputs.stock_session;
        if !session.is_null() {
            rule.set_item("stock_session", json_to_py(py, session)?)?;
        }
        let meta = py.import("axile.algorithms.core.base")?.call_method1(
            "resolve_algorithm_metadata",
            (name, owner.getattr("broker_type")?, &model),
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
        let tick: Option<f64> = broker
            .call_method1(
                "tick_size",
                (symbol, if quote.is_none() { &reference } else { &quote }),
            )?
            .extract()?;
        let function = meta.getattr("func")?.unbind();
        {
            let mut strategies = run.strategies.lock().unwrap();
            let strategy = strategies.get_mut(symbol).unwrap();
            strategy.tick = tick;
            strategy.function = Some(function);
            strategy.params = params.unbind();
            strategy.rules = rule.clone().unbind();
        }
        let mut policy = None;
        let mut bounds = ((None, None), (None, None));
        if offset {
            let settings = owner.getattr("config")?.getattr("futures_close_policy")?;
            policy = Some((
                broker
                    .call_method1("futures_exchange", (symbol,))?
                    .extract()?,
                settings.getattr("overrides")?.extract()?,
                settings.getattr("fallback")?.extract()?,
                settings.getattr("avoid_close_today")?.extract()?,
            ));
            bounds = broker
                .call_method1("futures_volume_bounds", (symbol,))?
                .extract()?;
        }
        let cap = if offset
            || matches!(
                spec.getattr("kind")?.extract::<&str>()?,
                "stock" | "board_lot"
            ) {
            py.import("axile.brokers.order_volume_limits")?
                .call_method1("user_max_single_order_size", (&rule,))?
                .extract()?
        } else {
            None
        };
        plans.push(
            build_plan((
                symbol.into(),
                spec.extract()?,
                model.extract()?,
                meta.getattr("option_exercise")?.extract()?,
                tick,
                bounds.0,
                bounds.1,
                cap,
                policy,
            ))
            .map_err(PyValueError::new_err)?,
        );
    }
    Ok(engine::Reply {
        plans: Some(plans),
        rejections: errors,
        ..Default::default()
    })
}
