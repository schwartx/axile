//! 执行目标、品种交易窗口和委托限制在同一轮计划上冻结。
use super::{algorithm::Run, engine::PyCommand};
use axile_storage::python::json_to_py;
use pyo3::{
    exceptions::{PyTypeError, PyValueError},
    prelude::*,
    types::{PyDict, PyTuple},
};
use crate::runtime::ledger::Ledger;
use axile_accounting::engine::{self,Plan,Rules};
use std::{collections::{HashMap,HashSet},sync::Arc};
use serde_json::Value;
pub(crate) type Market=(String,bool,i64,u16,Option<i64>);
pub(crate) struct PreparedExecution{
    pub start:Option<engine::Start>,
    pub deadlines:Arc<engine::Deadlines>,
    pub all_closed:bool,
}
impl PreparedExecution{
    pub fn closed_symbols(&self)->Vec<String>{self.start.as_ref().map(|s|s.targets.closed_symbols()).unwrap_or_default()}
}
pub(crate) struct Inputs{
    pub facts:Value,
    pub trigger:String,
    pub account_id:i64,
    pub deadlines:Arc<engine::Deadlines>,
}
impl Inputs{
    pub fn allows(&self,symbol:&str,now:f64)->bool{
        self.deadlines.get(symbol).is_some_and(|end|end.is_none_or(|t|now<t as f64))
    }
    pub fn algorithm(&self,product:Option<&str>)->&Value{
        product.and_then(|code|self.facts["product_algorithms"].get(code)).unwrap_or(&self.facts["algorithm"])
    }
    pub fn rules(&self,symbol:&str)->Value{
        let mut rule=self.facts["trade_rules"].get(symbol).cloned().unwrap_or_else(||serde_json::json!({}));
        if self.facts["target_mode"]=="quantity"{rule["sizing_mode"]="quantity".into();}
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

pub(crate) fn prepare_plan(
    book: &Ledger,
    facts: &serde_json::Value,
    clearing: bool,
    futures: bool,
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
        futures,
    );
    let held = book.lock().held_symbols()?;
    prepare(
        engine::Start {
            targets: inputs.into(),
            clearing,
        },
        held,
        market,
    )
}

pub(crate) fn prepare(
    mut start: engine::Start,
    held: HashSet<String>,
    market: Market,
) -> crate::runtime::Result<PreparedExecution> {
    let rows = start.targets.candidates(&held, |_| true);
    let symbols = rows.iter().filter(|r| !r.3).map(|r| r.0.clone()).collect();
    let deadlines = Arc::new(deadlines(market,symbols).map_err(crate::runtime::Error::invalid)?);
    let all_closed = !rows.is_empty() && deadlines.is_empty();
    start.targets.restrict(deadlines.clone(), rows);
    Ok(PreparedExecution {
        start: Some(start),
        deadlines,
        all_closed,
    })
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



pub(super) fn algorithm<'py>(py: Python<'py>, run: &Run, symbol: &str) -> PyResult<Bound<'py, PyAny>> {
    let inputs = &run.native.inputs;
    let product: Option<String> = if inputs.facts["product_algorithms"]
        .as_object()
        .is_some_and(|items| !items.is_empty())
    {
        Some(
            py.import("axile.shared.request")?
                .call_method1(
                    "product_key",
                    (&run.native.session.identity.broker_type, symbol),
                )?
                .extract()?,
        )
    } else {
        None
    };
    Ok(json_to_py(py, inputs.algorithm(product.as_deref()))?.into_bound(py))
}

pub(super) fn plan(py: Python<'_>, run: &Run, cmd: &PyCommand) -> PyResult<engine::Reply> {
    let owner = run.owner.bind(py);
    let broker = owner.getattr("broker")?;
    let model = owner.getattr("order_param_model")?;
    let offset = model.eq("offset")?;
    let inputs = &run.native.inputs;
    let quantity = inputs.facts["target_mode"] == "quantity";
    let assets = run.snapshot.lock().unwrap().clone_ref(py);
    let candidates = cmd.0.planning_inputs(quantity && offset);
    let pricing = py.import("axile.shared.pricing")?;
    let priced = pricing.getattr("Pricing")?;
    let converted = pricing.getattr("ConvertedPricing")?;
    let mut facts = HashMap::new();
    let mut rows = Vec::new();
    for (symbol, weight, probe) in candidates {
        let rule = json_to_py(py, &inputs.rules(symbol))?.into_bound(py);
        owner.call_method1("prepare_trade_symbol", (symbol,))?;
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
        .0
        .quote_requests(&run.native.engine.ledger.lock(), facts)
        .map_err(super::ledger::error)?;
    let quotes = owner.call_method1("planning_quotes", (blocking, PyTuple::new(py, refs)?))?;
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
        let name: String = config.get_item("method")?.extract()?;
        let strategies = run.strategies.bind(py);
        let strategy = match strategies.get_item(symbol)? {
            Some(s) => s.cast_into::<PyDict>()?,
            None => {
                let s = PyDict::new(py);
                s.set_item("name", &name)?;
                s.set_item("memory", PyDict::new(py))?;
                s.set_item("initial", py.None())?;
                strategies.set_item(symbol, &s)?;
                s
            }
        };
        let accepted = spec.is_instance(&priced)?;
        if accepted || (!strategy.contains("function")? && !quote.is_none()) {
            strategy.set_item("initial", &quote)?;
        }
        strategy.set_item("pricing", spec.is_instance(&converted)?.then_some(&spec))?;
        strategy.set_item("rejection", (!accepted).then_some(&spec))?;
        strategy.set_item("reference", &reference)?;
        if !accepted {
            errors.push(engine::pricing_rejection((
                symbol.into(),
                spec.getattr("reason_code")?.extract()?,
                spec.getattr("sizing_mode")?.extract()?,
                issue,
            )));
            continue;
        }
        let session = &inputs.facts["stock_session"];
        if !session.is_null() {
            rule.set_item("stock_session", json_to_py(py, session)?)?;
        }
        let meta = py.import("axile.algorithms.core.base")?.call_method1(
            "resolve_algorithm_metadata",
            (&name, owner.getattr("broker_type")?, &model),
        )?;
        let params = meta
            .call_method1("parse_params", (config.call_method1("get", ("params",))?,))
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
        let tick: Option<f64> = owner
            .call_method1(
                "tick_size",
                (symbol, if quote.is_none() { &reference } else { &quote }),
            )?
            .extract()?;
        strategy.set_item("tick", tick)?;
        strategy.set_item("function", meta.getattr("func")?)?;
        strategy.set_item("params", params)?;
        strategy.set_item("rules", &rule)?;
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
        plans.push(build_plan((
            symbol.into(),
            spec.extract()?,
            model.extract()?,
            meta.getattr("option_exercise")?.extract()?,
            tick,
            bounds.0,
            bounds.1,
            cap,
            policy,
        )).map_err(PyValueError::new_err)?);
    }
    Ok(engine::Reply {plans: Some(plans), rejections: errors, ..Default::default()})
}

