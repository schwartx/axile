//! 同一轮初次规划和重定价共用策略记忆，定量输入只取自本次报价。
use super::{
    algorithm::Run,
    engine::{Answer, PyCommand},
};
use axile_storage::python::json_to_py;
use pyo3::{
    exceptions::{PyTypeError, PyValueError},
    prelude::*,
    types::{PyDict, PyTuple},
};
use std::collections::HashMap;

fn algorithm<'py>(py: Python<'py>, run: &Run, symbol: &str) -> PyResult<Bound<'py, PyAny>> {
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

pub(super) fn plan(py: Python<'_>, run: &Run, cmd: &PyCommand) -> PyResult<Answer> {
    let owner = run.owner.bind(py);
    let broker = owner.getattr("broker")?;
    let model = owner.getattr("order_param_model")?;
    let offset = model.eq("offset")?;
    let inputs = &run.native.inputs;
    let quantity = inputs.facts["target_mode"] == "quantity";
    let assets = run.input(py, "snapshot")?;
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
            errors.push((
                symbol.into(),
                spec.getattr("reason_code")?.extract()?,
                spec.getattr("sizing_mode")?.extract()?,
                issue,
            ));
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
        plans.push((
            symbol.into(),
            spec.extract()?,
            model.extract()?,
            meta.getattr("option_exercise")?.extract()?,
            tick,
            bounds.0,
            bounds.1,
            cap,
            policy,
        ));
    }
    Ok((None, None, Some(plans), errors, None))
}

pub(super) fn result<'py>(
    py: Python<'py>,
    run: &Run,
    summary: axile_accounting::engine::Summary,
) -> PyResult<Bound<'py, PyAny>> {
    let result =
        super::output::execution_result(py, summary, run.input(py, "snapshot")?.extract()?)?
            .into_bound(py);
    let serialize = py
        .import("axile.shared.serialization")?
        .getattr("to_payload")?;
    for (key, row) in result
        .as_any()
        .get_item("symbol_results")?
        .cast::<PyDict>()?
        .iter()
    {
        let symbol = key.extract::<String>()?;
        let strategy = run.strategies.bind(py).get_item(&key)?;
        let name = if row.call_method1("pop", ("confirmation",))?.is_truthy()? {
            "POSITION-CONFIRMATION".to_owned()
        } else if let Some(s) = &strategy {
            s.get_item("name")?.extract()?
        } else {
            algorithm(py, run, &symbol)?.get_item("method")?.extract()?
        };
        row.set_item("algorithm", name)?;
        row.set_item("first_tick", py.None())?;
        row.set_item("memory", PyDict::new(py))?;
        if let Some(s) = strategy {
            let initial = s.get_item("initial")?;
            row.set_item("first_tick", &initial)?;
            row.set_item("memory", serialize.call1((s.get_item("memory")?,))?)?;
            let reference = s.get_item("reference")?;
            if !reference.is_none()
                && reference.getattr("reference_price")?.is_truthy()?
                && (initial.is_none() || !initial.getattr("book_valid")?.is_truthy()?)
            {
                let quote = PyDict::new(py);
                quote.set_item("price", reference.getattr("reference_price")?)?;
                quote.set_item("timestamp", reference.getattr("timestamp")?)?;
                result
                    .call_method1("setdefault", ("replay_reference_quotes", PyDict::new(py)))?
                    .set_item(&key, quote)?;
            }
            let rejection = s.get_item("rejection")?;
            let pricing = s.get_item("pricing")?;
            if !rejection.is_none() {
                row.set_item("sizing", rejection)?;
            } else if !pricing.is_none() && !row.get_item("sizing")?.is_none() {
                pricing.call_method1("annotate", (row.get_item("sizing")?,))?;
            }
        }
        row.set_item("sizing", serialize.call1((row.get_item("sizing")?,))?)?;
    }
    Ok(result.into_any())
}
