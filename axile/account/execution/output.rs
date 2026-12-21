//! 账户执行结论取自同一批品种结果，保留委托和首笔行情的原生快照。
use super::codec::{member, TargetSizingDecision};
use super::{assets::PyAssets, driver::Run, ledger::snapshot, payload};
use axile_accounting::{
    conclusion,
    engine::{ResultRow, Summary},
    sizing::Sizing,
};
use axile_storage::number_value;
use pyo3::prelude::*;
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

pub(super) fn sizing_model<'py>(
    py: Python<'py>,
    symbol: &str,
    sizing: &Sizing,
) -> PyResult<Bound<'py, TargetSizingDecision>> {
    let row = sizing_row(symbol, sizing, Value::Null);
    let fields = axile_storage::python::json_to_py(py, &row)?;
    let status = row["status"].as_str().unwrap();
    fields
        .bind(py)
        .set_item("status", member(py, "TargetSizingStatus", status)?)?;
    let model = Bound::new(py, TargetSizingDecision)?;
    model
        .getattr("__dict__")?
        .call_method1("update", (fields,))?;
    Ok(model)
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
