//! 账户执行结论取自同一批品种结果，保留委托、成交和首笔行情的原生快照。
use super::{
    assets::PyAssets,
    facts::{PyOrder, PyTrade},
    price::PyPrice,
    request::PyInput,
};
use axile_accounting::conclusion::{self, Evidence, CLOSED};
use pyo3::{
    prelude::*,
    types::{PyDict, PyList},
};
use std::collections::HashMap;

#[pyfunction]
pub(super) fn execution_outcome(status: &str, terminated: bool) -> PyResult<&'static str> {
    if terminated {
        return Ok("terminated");
    }
    conclusion::outcome_from_status(status)
        .ok_or_else(|| pyo3::exceptions::PyKeyError::new_err(status.to_owned()))
}
#[pyfunction]
pub(super) fn is_success_status(status: &str) -> bool {
    conclusion::success(status)
}

fn evidence(value: &Bound<'_, PyAny>) -> PyResult<Evidence> {
    let get = |key: &str| match value.cast::<PyDict>() {
        Ok(row) => row.get_item(key),
        Err(_) => value.getattr(key).map(Some).or_else(|err| {
            if err.is_instance_of::<pyo3::exceptions::PyAttributeError>(value.py()) {
                Ok(None)
            } else {
                Err(err)
            }
        }),
    };
    let text = |key: &str| -> PyResult<String> {
        Ok(get(key)?.and_then(|v| v.extract().ok()).unwrap_or_default())
    };
    let present = |key: &str| -> PyResult<bool> {
        Ok(get(key)?
            .map(|v| v.is_truthy())
            .transpose()?
            .unwrap_or(false))
    };
    Ok(Evidence {
        status: text("status")?,
        closed: text("reason_code")? == CLOSED,
        traded: present("orders")? || present("trades")?,
    })
}

#[pyfunction]
pub(super) fn normal_session_skip(result: &Bound<'_, PyAny>) -> PyResult<bool> {
    Ok(evidence(result)?.skipped())
}

#[pyfunction]
pub(super) fn session_closed_scope(result: &Bound<'_, PyAny>) -> PyResult<Option<&'static str>> {
    let Ok(row) = result.cast::<PyDict>() else {
        return Ok(None);
    };
    if row
        .get_item("task_status")?
        .is_some_and(|v| v.extract::<String>().ok().as_deref() == Some("TERMINATED"))
    {
        return Ok(None);
    }
    let head = evidence(result)?;
    if !head.closed {
        return Ok(None);
    }
    let Some(items) = row.get_item("symbol_results")? else {
        return Ok(head.scope(std::iter::empty()));
    };
    let Ok(symbols) = items.cast::<PyDict>() else {
        return Ok(None);
    };
    let mut facts = Vec::with_capacity(symbols.len());
    for (_, item) in symbols.iter() {
        if !item.is_instance_of::<PyDict>() {
            return Ok(None);
        }
        facts.push(evidence(&item)?);
    }
    Ok(head.scope(facts.into_iter().map(Some)))
}

type Quotes = HashMap<String, Py<PyPrice>>;

pub(super) fn symbols(
    summary: axile_accounting::engine::Summary,
    strategies: &Bound<'_, PyDict>,
    quotes: &mut Quotes,
    inputs: Option<&Py<PyInput>>,
    assets: Option<&Py<PyAssets>>,
) -> PyResult<Py<PyDict>> {
    let py = strategies.py();

    let results = PyDict::new(py);

    for (row, decision, sizing) in summary.rows {
        let (
            symbol,
            state,
            (start, target, final_volume, expected, confirmed),
            issue,
            orders,
            trades,
        ) = row;
        let fields = PyDict::new(py);
        fields.set_item("symbol", &symbol)?;
        fields.set_item("status", state)?;
        fields.set_item("start_volume", start)?;
        fields.set_item("target_volume", target)?;
        fields.set_item("final_volume", final_volume)?;
        fields.set_item("expected_volume", expected)?;
        fields.set_item("position_confirmed", confirmed)?;
        fields.set_item("reason_code", issue.as_ref().map(|v| &v.0))?;
        fields.set_item("outcome_reason", issue.as_ref().map(|v| &v.1))?;
        fields.set_item(
            "orders",
            PyList::new(py, orders.into_iter().map(PyOrder::from))?,
        )?;
        fields.set_item(
            "trades",
            PyList::new(py, trades.into_iter().map(PyTrade::from))?,
        )?;
        fields.set_item("error", decision.error)?;
        fields.set_item("outcome", execution_outcome(state, false)?)?;
        fields.set_item("algorithm", "")?;
        fields.set_item("first_tick", py.None())?;
        fields.set_item("memory", PyDict::new(py))?;
        fields.set_item("sizing", py.None())?;
        fields.set_item("reason_family", decision.family)?;
        let strategy = strategies.get_item(&symbol)?;
        if decision.confirmation && inputs.is_some() {
            fields.set_item("algorithm", "POSITION-CONFIRMATION")?;
        } else if let Some(s) = &strategy {
            fields.set_item("algorithm", s.getattr("name")?)?;
        } else if let Some(input) = inputs {
            let config = input.get().get_symbol_algorithm(py, &symbol)?;
            let method = match config.bind(py).get_item("method")? {
                Some(m) if m.is_truthy()? => Some(m),
                _ => input.get().algorithm(py)?.bind(py).get_item("method")?,
            };
            if let Some(method) = method {
                fields.set_item("algorithm", method.str()?)?;
            } else {
                fields.set_item("algorithm", "SINGLE-MAKER")?;
            }
        }
        if let Some(s) = strategy {
            let tick = s.getattr("initial")?;
            if !quotes.is_empty()
                && !tick.is_none()
                && tick.extract::<Py<PyPrice>>()?.get().book_valid()
            {
                quotes.remove(&symbol);
            }
            fields.set_item("first_tick", tick)?;
            fields.set_item("memory", s.getattr("memory")?)?;
            let rejected = s.getattr("rejection")?;
            if !rejected.is_none() {
                fields.set_item("sizing", rejected)?;
            } else if let Some(size) = sizing.as_ref() {
                let sizing = super::engine::sizing_model(py, &symbol, size)?;
                let pricing = s.getattr("pricing")?;
                if !pricing.is_none() {
                    pricing.call_method1("annotate", (&sizing,))?;
                }
                fields.set_item("sizing", sizing)?;
            }
        }
        if let Some(assets) = assets {
            let model = py.import("axile.executor.models.execution_result")?;
            fields.set_item("account_assets", assets)?;
            fields.set_item("status", model.getattr("ExecutionStatus")?.call1((state,))?)?;
            fields.del_item("outcome")?;
            if let Some(family) = decision.family {
                fields.set_item(
                    "reason_family",
                    model.getattr("ExecutionReasonFamily")?.call1((family,))?,
                )?;
            }
            results.set_item(
                symbol,
                model.getattr("AlgorithmResult")?.call((), Some(&fields))?,
            )?;
        } else {
            results.set_item(symbol, fields)?;
        }
    }
    Ok(results.unbind())
}

pub(super) fn stage(
    request: &Bound<'_, PyDict>,
    assets: Py<PyAssets>,
    results: Py<PyDict>,
    quotes: Quotes,
    notification: Option<&Bound<'_, PyAny>>,
) -> PyResult<Py<PyAny>> {
    let py = request.py();
    let result = request
        .as_any()
        .get_item("raw_result")?
        .cast_into::<PyDict>()?;
    let state = result.as_any().get_item("status")?.extract::<String>()?;
    result.set_item("success", conclusion::success(&state))?;
    result.set_item("outcome", execution_outcome(&state, false)?)?;
    result.set_item("symbol_results", &results)?;
    result.set_item("account_assets", &assets)?;
    let refs = PyDict::new(py);
    for (symbol, quote) in quotes {
        let q = quote.get();
        let price = q.reference_price();
        if price != 0. {
            let item = PyDict::new(py);
            item.set_item("price", price)?;
            item.set_item("timestamp", q.timestamp)?;
            refs.set_item(symbol, item)?;
        }
    }
    if !refs.is_empty() {
        result.set_item("replay_reference_quotes", refs)?;
    }
    if let Some(build) = notification {
        request.set_item("notification", build.call1((&assets, &results))?)?;
    }
    let path = request.as_any().get_item("database")?;
    request.del_item("database")?;
    // 两个独立扩展间只编码一次，渠道快照沿用既有字段与精度规则。
    let kwargs = PyDict::new(py);
    let export = py
        .import("axile.common.serialization")?
        .getattr("to_payload")?;
    let options = PyDict::new(py);
    options.set_item("mode", "json")?;
    let default = py
        .import("functools")?
        .getattr("partial")?
        .call((export,), Some(&options))?;
    kwargs.set_item("default", default)?;
    kwargs.set_item("ensure_ascii", false)?;
    let encoded = py
        .import("json")?
        .getattr("dumps")?
        .call((request,), Some(&kwargs))?;
    request.del_item("raw_result")?;
    request.call_method1("pop", ("notification", py.None()))?;
    Ok(py
        .import("axile.server._native._core")?
        .getattr("stage_execution")?
        .call1((path, encoded))?
        .unbind())
}

pub(super) fn stage_closed(
    py: Python<'_>,
    (code, issue, rows): axile_accounting::resident::ClosedSession,
    request: &Bound<'_, PyDict>,
    notification: Option<&Bound<'_, PyAny>>,
) -> PyResult<Py<PyAny>> {
    let head = request.as_any().get_item("raw_result")?;
    head.set_item("status", if issue.is_some() { "BLOCKED" } else { "NOOP" })?;
    head.set_item("reason_code", code)?;
    head.set_item("error", issue)?;
    head.set_item(
        "outcome_reason",
        issue.unwrap_or(conclusion::CLOSED_MESSAGE),
    )?;
    head.get_item("memory")?
        .set_item("message", conclusion::CLOSED_MESSAGE)?;
    let mut groups = HashMap::<String, Vec<PyOrder>>::new();
    for (row, execution) in rows {
        let orders = groups.entry(row.0 .0.clone()).or_default();
        let mut order = PyOrder::from(row);
        order.execution_id = execution;
        orders.push(order);
    }
    let results = PyDict::new(py);
    for (symbol, orders) in groups {
        let fields = PyDict::new(py);
        fields.set_item("symbol", &symbol)?;
        fields.set_item("orders", orders)?;
        fields.set_item("trades", PyList::empty(py))?;
        fields.set_item("status", "BLOCKED")?;
        fields.set_item("outcome", "blocked")?;
        fields.set_item("reason_code", CLOSED)?;
        fields.set_item("error", "非交易时段，仍有未决委托")?;
        fields.set_item("outcome_reason", "非交易时段，仍有未决委托")?;
        results.set_item(symbol, fields)?;
    }
    stage(
        request,
        Py::new(py, PyAssets::unavailable(py)?)?,
        results.unbind(),
        Quotes::new(),
        notification,
    )
}

// 仅用于新写入。历史记录读取保留原始结论与缺省字段。
#[pyfunction]
pub(super) fn record_conclusion(
    row: &Bound<'_, PyDict>,
    succeeded: bool,
    terminated: bool,
    message: &str,
) -> PyResult<bool> {
    let scope = if succeeded || terminated {
        None
    } else {
        session_closed_scope(row.as_any())?
    };
    let task = conclusion::task_status(terminated, succeeded, scope);
    if task != "FAILED" || !row.contains("task_status")? {
        row.set_item("task_status", task)?;
    }
    if terminated {
        row.set_item("outcome", "terminated")?;
    } else {
        if !succeeded {
            for (key, value) in [
                ("status", "FAILED"),
                ("error", message),
                ("outcome_reason", message),
            ] {
                if !row.contains(key)? {
                    row.set_item(key, value)?;
                }
            }
            if scope.is_some()
                && !row
                    .get_item("outcome_reason")?
                    .map(|v| v.is_truthy())
                    .transpose()?
                    .unwrap_or(false)
            {
                let issue = row
                    .get_item("error")?
                    .and_then(|v| v.extract::<String>().ok())
                    .filter(|s| !s.is_empty());
                row.set_item("outcome_reason", issue.as_deref().unwrap_or(message))?;
            }
        }
        if let Some(status) = row
            .get_item("status")?
            .and_then(|v| v.extract::<String>().ok())
        {
            if let Some(outcome) = conclusion::outcome_from_status(&status) {
                row.set_item("outcome", outcome)?;
            }
        }
    }
    Ok(scope.is_some())
}
