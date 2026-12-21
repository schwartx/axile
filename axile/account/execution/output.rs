//! 账户执行结论取自同一批品种结果，保留委托和首笔行情的原生快照。
use super::{assets::PyAssets, facts::PyOrder, payload};
use axile_accounting::conclusion::{self, Evidence, CLOSED};
use pyo3::{
    prelude::*,
    types::{PyDict, PyList},
};
use serde_json::json;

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

pub(super) fn execution_result(
    py: Python<'_>,
    summary: axile_accounting::engine::Summary,
    assets: Py<PyAssets>,
) -> PyResult<Py<PyDict>> {
    let head = PyDict::new(py);
    head.set_item("status", summary.status)?;
    head.set_item("error", summary.error)?;
    head.set_item("reason_code", summary.reason_code)?;
    head.set_item("outcome_reason", summary.outcome_reason)?;
    let memory = PyDict::new(py);
    if summary.empty_clear && assets.get().empty() {
        memory.set_item("message", "当前账户无持仓，无需清仓")?;
    }
    head.set_item("memory", memory)?;
    let assets = if summary.unavailable {
        Py::new(py, PyAssets::unavailable(py)?)?
    } else {
        assets
    };
    head.set_item("account_assets", assets)?;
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
        fields.set_item("outcome", execution_outcome(state, false)?)?;
        fields.set_item("confirmation", decision.confirmation)?;
        fields.set_item(
            "sizing",
            sizing
                .as_ref()
                .map(|size| super::engine::sizing_model(py, &symbol, size))
                .transpose()?,
        )?;
        results.set_item(symbol, fields)?;
    }
    head.set_item("symbol_results", results)?;
    Ok(head.unbind())
}

#[pyfunction]
pub(super) fn stage_execution(request: &Bound<'_, PyDict>) -> PyResult<Py<PyAny>> {
    let py = request.py();
    let mut data = payload(request)?;
    let result = &mut data["raw_result"];
    let state = result["status"]
        .as_str()
        .ok_or_else(|| pyo3::exceptions::PyValueError::new_err("缺少执行状态"))?;
    let outcome = execution_outcome(state, false)?;
    result["success"] = json!(conclusion::success(state));
    result["outcome"] = json!(outcome);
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
    Ok(out.into_any().unbind())
}

pub(crate) fn closed_result(
    py: Python<'_>,
    (code, issue, rows): axile_accounting::resident::ClosedSession,
) -> PyResult<Py<PyDict>> {
    let head = PyDict::new(py);
    head.set_item("status", if issue.is_some() { "BLOCKED" } else { "NOOP" })?;
    head.set_item("reason_code", code)?;
    head.set_item("error", issue)?;
    head.set_item(
        "outcome_reason",
        issue.unwrap_or(conclusion::CLOSED_MESSAGE),
    )?;
    let memory = PyDict::new(py);
    memory.set_item("message", conclusion::CLOSED_MESSAGE)?;
    head.set_item("memory", memory)?;
    head.set_item("account_assets", PyAssets::unavailable(py)?)?;
    let symbols = PyDict::new(py);
    for (row, execution) in rows {
        let symbol = &row.0 .0;
        let orders = match symbols.get_item(symbol)? {
            Some(item) => item.get_item("orders")?.cast_into::<PyList>()?,
            None => {
                let fields = PyDict::new(py);
                fields.set_item("symbol", symbol)?;
                fields.set_item("status", "BLOCKED")?;
                fields.set_item("outcome", "blocked")?;
                fields.set_item("reason_code", CLOSED)?;
                fields.set_item("error", issue)?;
                fields.set_item("outcome_reason", issue)?;
                let orders = PyList::empty(py);
                fields.set_item("orders", &orders)?;
                symbols.set_item(symbol, fields)?;
                orders
            }
        };
        let mut order = PyOrder::from(row);
        order.execution_id = execution;
        orders.append(order)?;
    }
    head.set_item("symbol_results", symbols)?;
    Ok(head.unbind())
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

pub(super) fn result<'py>(
    py: Python<'py>,
    run: &super::algorithm::Run,
    summary: axile_accounting::engine::Summary,
) -> PyResult<Bound<'py, PyAny>> {
    let assets = run.snapshot.lock().unwrap().clone_ref(py);
    let result = execution_result(py, summary, assets)?.into_bound(py);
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
            super::planning::algorithm(py, run, &symbol)?.get_item("method")?.extract()?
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
