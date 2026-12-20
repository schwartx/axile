//! 账户执行结论取自同一批品种结果，保留委托和首笔行情的原生快照。
use super::{assets::PyAssets, facts::PyOrder, price::PyPrice};
use axile_accounting::conclusion::{self, Evidence, CLOSED};
use pyo3::{
    prelude::*,
    types::{PyDict, PyList},
};
use serde_json::{json, Value};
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
    inputs: Option<&Bound<'_, PyAny>>,
    assets: Option<&Py<PyAssets>>,
) -> PyResult<Py<PyDict>> {
    let py = strategies.py();

    let results = PyDict::new(py);

    for (row, decision, sizing) in summary.rows {
        let (symbol, state, (start, target, final_volume, expected, confirmed), issue, orders) =
            row;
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
        fields.set_item("error", decision.error)?;

        fields.set_item("reason_family", decision.family)?;
        strategy_fields(
            &fields,
            &symbol,
            strategies,
            quotes,
            inputs,
            decision.confirmation,
            sizing.as_ref(),
        )?;

        if let Some(assets) = assets {
            fields.set_item("account_assets", assets)?;
        } else {
            fields.set_item("outcome", execution_outcome(state, false)?)?;
        }
        results.set_item(symbol, fields)?;
    }
    Ok(results.unbind())
}

fn strategy_fields(
    fields: &Bound<'_, PyDict>,
    symbol: &str,
    strategies: &Bound<'_, PyDict>,
    quotes: &mut Quotes,
    inputs: Option<&Bound<'_, PyAny>>,
    confirmation: bool,
    sizing: Option<&axile_accounting::sizing::Sizing>,
) -> PyResult<()> {
    let py = strategies.py();
    fields.set_item("algorithm", "")?;
    fields.set_item("first_tick", py.None())?;
    fields.set_item("memory", PyDict::new(py))?;
    fields.set_item("sizing", py.None())?;

    let strategy = strategies.get_item(symbol)?;
    if confirmation && inputs.is_some() {
        fields.set_item("algorithm", "POSITION-CONFIRMATION")?;
    } else if let Some(s) = &strategy {
        fields.set_item("algorithm", s.getattr("name")?)?;
    } else if let Some(input) = inputs {
        fields.set_item("algorithm", input.call1((symbol,))?)?;
    }
    if let Some(s) = strategy {
        let tick = s.getattr("initial")?;
        if !quotes.is_empty()
            && !tick.is_none()
            && tick.extract::<Py<PyPrice>>()?.get().book_valid()
        {
            quotes.remove(symbol);
        }
        fields.set_item("first_tick", tick)?;
        fields.set_item("memory", s.getattr("memory")?)?;
        let rejected = s.getattr("rejection")?;
        if !rejected.is_none() {
            fields.set_item("sizing", rejected)?;
        } else if let Some(size) = sizing {
            fields.set_item("sizing", super::engine::sizing_fields(py, symbol, size)?)?;
        }
    }
    Ok(())
}

// 只读取渠道与算法提供的动态字段，不经过整份执行结果的 JSON 往返。
fn payload(obj: &Bound<'_, PyAny>) -> PyResult<Value> {
    use pyo3::types::{PyBool, PyFloat, PyInt, PyString, PyTuple};
    if obj.is_none() {
        return Ok(Value::Null);
    }
    if let Ok(s) = obj.cast::<PyString>() {
        return Ok(Value::String(s.to_string_lossy().into_owned()));
    }
    if let Ok(b) = obj.cast::<PyBool>() {
        return Ok(Value::Bool(b.is_true()));
    }
    if let Ok(f) = obj.cast::<PyFloat>() {
        return Ok(axile_storage::number_value(f.value()));
    }
    if let Ok(n) = obj.cast::<PyInt>() {
        return n
            .str()?
            .to_str()?
            .parse::<serde_json::Number>()
            .map(Value::Number)
            .map_err(|e| pyo3::exceptions::PyValueError::new_err(e.to_string()));
    }
    if let Ok(d) = obj.cast::<PyDict>() {
        let mut out = serde_json::Map::with_capacity(d.len());
        for (k, v) in d.iter() {
            out.insert(k.str()?.to_str()?.to_owned(), payload(&v)?);
        }
        return Ok(Value::Object(out));
    }
    if obj.is_instance_of::<PyList>() || obj.is_instance_of::<PyTuple>() {
        return obj
            .try_iter()?
            .map(|item| payload(&item?))
            .collect::<PyResult<Vec<_>>>()
            .map(Value::Array);
    }
    if let Ok(order) = obj.cast::<PyOrder>() {
        return Ok(order.get().record());
    }
    macro_rules! snapshot {
        ($($kind:ty),*) => {
            $(if let Ok(view) = obj.cast::<$kind>() {
                return payload(view.get()._snapshot(obj.py())?.as_any());
            })*
        };
    }
    snapshot!(
        PyPrice,
        PyAssets,
        super::assets::PyPosition,
        super::assets::PyFee,
        super::facts::PyTrade
    );
    if let Ok(fields) = obj.getattr("__dataclass_fields__") {
        let mut out = serde_json::Map::new();
        for (key, field) in fields.cast::<PyDict>()?.iter() {
            let metadata = field.getattr("metadata")?;
            if !metadata.contains("exclude")? || !metadata.get_item("exclude")?.is_truthy()? {
                let name: String = key.extract()?;
                out.insert(name.clone(), payload(&obj.getattr(name)?)?);
            }
        }
        return Ok(Value::Object(out));
    }
    Err(pyo3::exceptions::PyTypeError::new_err(
        "无法转换交易扩展字段",
    ))
}

pub(super) fn stage_summary(
    request: &Bound<'_, PyDict>,
    assets: Py<PyAssets>,
    summary: axile_accounting::engine::Summary,
    strategies: &Bound<'_, PyDict>,
    mut quotes: Quotes,
    inputs: &Bound<'_, PyAny>,
) -> PyResult<(Py<PyDict>, Py<PyAssets>)> {
    let data = request.copy()?;
    let result = request
        .as_any()
        .get_item("raw_result")?
        .cast_into::<PyDict>()?
        .copy()?;
    data.set_item("raw_result", &result)?;
    result.set_item("status", summary.status)?;
    result.set_item("error", &summary.error)?;
    result.set_item("reason_code", &summary.reason_code)?;
    result.set_item("outcome_reason", &summary.outcome_reason)?;
    if summary.empty_clear && assets.get().empty() {
        let memory = result
            .as_any()
            .get_item("memory")?
            .cast_into::<PyDict>()?
            .copy()?;
        memory.set_item("message", "当前账户无持仓，无需清仓")?;
        result.set_item("memory", memory)?;
    }
    let assets = if summary.unavailable {
        Py::new(request.py(), PyAssets::unavailable(request.py())?)?
    } else {
        assets
    };
    let rows = symbols(summary, strategies, &mut quotes, Some(inputs), None)?;
    result.set_item("symbol_results", rows)?;
    let references = PyDict::new(request.py());
    for (symbol, quote) in quotes {
        let q = quote.get();
        let price = q.reference_price();
        if price != 0. {
            let row = PyDict::new(request.py());
            row.set_item("price", price)?;
            row.set_item("timestamp", q.timestamp)?;
            references.set_item(symbol, row)?;
        }
    }
    if !references.is_empty() {
        result.set_item("replay_reference_quotes", references)?;
    }
    Ok((data.unbind(), assets))
}

#[pyfunction]
pub(super) fn _stage(
    request: &Bound<'_, PyDict>,
    assets: Py<PyAssets>,
    notification: Option<&Bound<'_, PyAny>>,
) -> PyResult<Py<PyAny>> {
    stage(request.py(), payload(request)?, assets, notification)
}

fn stage(
    py: Python<'_>,
    mut data: Value,
    assets: Py<PyAssets>,
    notification: Option<&Bound<'_, PyAny>>,
) -> PyResult<Py<PyAny>> {
    let result = &mut data["raw_result"];
    let state = result["status"].as_str().unwrap();
    let outcome = execution_outcome(state, false)?;
    result["success"] = json!(conclusion::success(state));
    result["outcome"] = json!(outcome);
    result["account_assets"] = payload(assets.bind(py))?;
    let fields = notification
        .map(|notify| notify.call1((&assets,)))
        .transpose()?;
    let path = data["database"]
        .as_str()
        .ok_or_else(|| pyo3::exceptions::PyValueError::new_err("缺少数据库路径"))?
        .to_owned();
    let receipt = py
        .detach(move || axile_storage::stage_execution(&path, data))
        .map_err(|e| axile_storage::python::NativeError::new_err((e.code, e.error)))?;
    let out = PyDict::new(py);
    out.set_item("record_id", receipt["record_id"].as_i64())?;
    out.set_item("status", receipt["status"].as_str())?;
    out.set_item("notification", fields)?;
    Ok(out.into_any().unbind())
}

pub(super) fn stage_closed(
    py: Python<'_>,
    (code, issue, rows): axile_accounting::resident::ClosedSession,
    request: &Bound<'_, PyDict>,
    notification: Option<&Bound<'_, PyAny>>,
) -> PyResult<Py<PyAny>> {
    let mut data = payload(request)?;
    let head = &mut data["raw_result"];
    head["status"] = json!(if issue.is_some() { "BLOCKED" } else { "NOOP" });
    head["reason_code"] = json!(code);
    head["error"] = json!(issue);
    head["outcome_reason"] = json!(issue.unwrap_or(conclusion::CLOSED_MESSAGE));
    head["memory"]["message"] = json!(conclusion::CLOSED_MESSAGE);
    let mut groups = HashMap::<String, Vec<Value>>::new();
    for (row, execution) in rows {
        let orders = groups.entry(row.0 .0.clone()).or_default();
        let mut order = PyOrder::from(row);
        order.execution_id = execution;
        orders.push(order.record());
    }
    let mut symbols = serde_json::Map::new();
    for (symbol, orders) in groups {
        let mut row = json!({"symbol":symbol,"status":"BLOCKED","outcome":"blocked",
        "reason_code":CLOSED,"error":"非交易时段，仍有未决委托","outcome_reason":"非交易时段，仍有未决委托"});
        row["orders"] = Value::Array(orders);
        symbols.insert(symbol, row);
    }
    head["symbol_results"] = Value::Object(symbols);
    stage(
        py,
        data,
        Py::new(py, PyAssets::unavailable(py)?)?,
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
