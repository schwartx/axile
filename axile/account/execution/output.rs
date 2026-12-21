//! 账户执行结论取自同一批品种结果，保留委托和首笔行情的原生快照。
use super::{assets::PyAssets, driver::Run, ledger::snapshot, payload};
use axile_accounting::{
    conclusion::{self, Evidence, CLOSED},
    engine::{ResultRow, Summary},
    sizing::Sizing,
};
use axile_storage::number_value;
use pyo3::{prelude::*, types::PyDict};
use serde_json::{json, Value};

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

fn summary_fields(summary: &Summary, empty: bool) -> Value {
    let memory = if summary.empty_clear && empty {
        json!({"message":"当前账户无持仓，无需清仓"})
    } else {
        json!({})
    };
    json!({
        "status":summary.status, "error":summary.error, "reason_code":summary.reason_code,
        "outcome_reason":summary.outcome_reason, "memory":memory, "symbol_results":{}
    })
}

fn number(value: Option<f64>) -> Value {
    value.map_or(Value::Null, number_value)
}

fn symbol_fields(row: &ResultRow, decision: &conclusion::Decision) -> crate::runtime::Result<Value> {
    let (symbol, state, (start, target, final_volume, expected, confirmed), issue, _) = row;
    let outcome = conclusion::outcome_from_status(state)
        .ok_or_else(|| crate::runtime::Error::invalid("无效执行状态"))?;
    Ok(json!({
        "symbol":symbol, "status":state, "start_volume":number(*start),
        "target_volume":number(*target), "final_volume":number(*final_volume),
        "expected_volume":number(*expected), "position_confirmed":confirmed,
        "reason_code":issue.as_ref().map(|v| &v.0), "outcome_reason":issue.as_ref().map(|v| &v.1),
        "error":decision.error, "reason_family":decision.family, "outcome":outcome
    }))
}

pub(in crate::runtime) fn sizing_row(symbol: &str, size: &Sizing, conversion: Value) -> Value {
    let (equity, raw, target, current, step, unit, value, minimum, reason) = size.values;
    json!({
        "symbol":symbol, "sizing_mode":size.mode, "account_weight":number_value(size.weight),
        "equity":number_value(equity), "reference_price":number(size.price),
        "unit_multiplier":number(size.multiplier), "unit_notional":number(unit),
        "target_notional":number(value), "raw_quantity":number(raw), "target_quantity":number(target),
        "current_quantity":number(current), "quantity_step":number(step), "min_quantity":number(size.minimum),
        "min_notional":number(minimum), "reason_code":reason,
        "status":if target.is_some() {"SIZED"} else {"UNAVAILABLE"},
        "value_conversion":if target.is_some() {conversion} else {Value::Null}
    })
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

pub(super) fn result(
    py: Python<'_>,
    run: &Run,
    summary: Summary,
) -> PyResult<Value> {
    let assets = run.snapshot.lock().unwrap().clone_ref(py);
    let mut result = summary_fields(&summary, assets.get().empty());
    result["account_assets"] = if summary.unavailable {
        payload(Py::new(py, PyAssets::unavailable(py)?)?.bind(py))?
    } else {
        payload(assets.bind(py))?
    };
    let serialize = py
        .import("axile.shared.serialization")?
        .getattr("to_payload")?;
    let export = |item: &Py<PyAny>| payload(&serialize.call1((item,))?);
    // 工作线程和算法均已退出，序列化 Python 对象期间不持有策略锁。
    let strategies = std::mem::take(&mut *run.strategies.lock().unwrap());
    for (row, decision, sizing) in summary.rows {
        let mut fields = symbol_fields(&row, &decision)?;
        let symbol = &row.0;
        let strategy = strategies.get(symbol);
        fields["orders"] = Value::Array(
            row.4
                .iter()
                .map(|order| snapshot::order(order, None))
                .collect(),
        );
        fields["algorithm"] = if decision.confirmation {
            json!("POSITION-CONFIRMATION")
        } else if let Some(s) = strategy {
            json!(s.name)
        } else {
            super::planning::algorithm(py, run, symbol)?["method"].clone()
        };
        fields["first_tick"] = Value::Null;
        fields["memory"] = json!({});
        if let Some(s) = strategy {
            if let Some(initial) = &s.initial {
                fields["first_tick"] = payload(initial.bind(py))?;
            }
            fields["memory"] = export(s.memory.as_any())?;
            if let Some(reference) = s.reference.as_ref().map(Py::get) {
                if reference.reference_price() != 0.
                    && !s.initial.as_ref().is_some_and(|q| q.get().book_valid())
                {
                    result["replay_reference_quotes"][symbol] = json!({"price": reference.reference_price(), "timestamp": reference.timestamp});
                }
            }
        }
        fields["sizing"] = if let Some(rejection) = strategy.and_then(|s| s.rejection.as_ref()) {
            export(rejection)?
        } else if let Some(size) = sizing {
            let conversion = strategy
                .and_then(|s| s.conversion.as_ref())
                .filter(|_| size.values.2.is_some())
                .map(export)
                .transpose()?
                .unwrap_or(Value::Null);
            sizing_row(symbol, &size, conversion)
        } else {
            Value::Null
        };
        result["symbol_results"][symbol] = fields;
    }
    Ok(result)
}
