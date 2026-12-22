//! 账户执行结论取自同一批品种结果，保留委托和首笔行情的原生快照。
#[cfg(feature = "python")]
use super::codec::member;
use super::driver::Run;
use super::ledger::snapshot;
#[cfg(feature = "python")]
use super::payload;
use axile_accounting::{
    assets::Conversion,
    conclusion,
    engine::{ResultRow, Summary},
    sizing::Sizing,
};
use axile_storage::number_value;
#[cfg(feature = "python")]
use pyo3::prelude::*;
use serde_json::{json, Value};

#[cfg(feature = "python")]
#[pyfunction]
pub(super) fn execution_outcome(status: &str, terminated: bool) -> PyResult<&'static str> {
    if terminated {
        return Ok("terminated");
    }
    conclusion::outcome_from_status(status)
        .ok_or_else(|| pyo3::exceptions::PyKeyError::new_err(status.to_owned()))
}
#[cfg(feature = "python")]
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

fn symbol_fields(
    row: &ResultRow,
    decision: &conclusion::Decision,
) -> crate::runtime::Result<Value> {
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

#[cfg(feature = "python")]
#[pyclass(module = "axile.shared._native._trading")]
pub(crate) struct TargetSizingDecision {
    sizing: Sizing,
    #[pyo3(get, set)]
    symbol: String,
    #[pyo3(get, set)]
    status: Py<PyAny>,
    #[pyo3(get, set)]
    value_conversion: Option<Py<PyAny>>,
    reason: Option<String>,
}

#[cfg(feature = "python")]
impl TargetSizingDecision {
    pub(in crate::runtime) fn payload(&self, py: Python<'_>) -> PyResult<Value> {
        let mut row = sizing_row(&self.symbol, &self.sizing, None, "");
        row["status"] = payload(self.status.bind(py))?;
        row["reason_code"] = self.reason_code().into();
        if let Some(conversion) = &self.value_conversion {
            row["value_conversion"] = payload(conversion.bind(py))?;
        }
        Ok(row)
    }

    pub(super) fn from_sizing(
        py: Python<'_>,
        symbol: &str,
        sizing: Sizing,
        conversion: Option<&Conversion>,
        broker: &str,
    ) -> PyResult<Self> {
        let status = if sizing.values.2.is_some() {
            "SIZED"
        } else {
            "UNAVAILABLE"
        };
        let value_conversion = if sizing.values.2.is_some() {
            super::codec::evidence(py, conversion)?.map(Py::into_any)
        } else {
            None
        };
        let reason = match sizing_reason(broker, sizing.values.8) {
            std::borrow::Cow::Owned(code) => Some(code),
            _ => None,
        };
        Ok(Self {
            sizing,
            symbol: symbol.to_owned(),
            status: member(py, "TargetSizingStatus", status)?.unbind(),
            value_conversion,
            reason,
        })
    }
}

// Python dataclass 的初始化和字段修改直接写入同一份 Sizing。
#[cfg(feature = "python")]
macro_rules! sizing_fields {
    ($($name:ident, $setter:ident: $ty:ty = $field:ident $(.$index:tt)?;)*) => {
        #[pymethods]
        #[cfg(feature="python")]
impl TargetSizingDecision {
            #[new]
            #[pyo3(signature=(**_kwargs))]
            fn new(py: Python<'_>, _kwargs: Option<&Bound<'_, pyo3::types::PyDict>>) -> Self {
                Self {
                    sizing: Sizing {
                        mode: String::new(), weight: 0., price: None, multiplier: None,
                        minimum: None, values: Default::default(),
                    },
                    symbol: String::new(), status: py.None(), value_conversion: None, reason: None,
                }
            }
            #[getter]
            fn reason_code(&self) -> &str {
                self.reason.as_deref().unwrap_or(self.sizing.values.8)
            }
            #[setter]
            fn set_reason_code(&mut self, value: String) {
                self.reason = Some(value);
            }
            $(
                #[getter]
                fn $name(&self) -> &$ty { &self.sizing.$field $(.$index)? }
                #[setter]
                fn $setter(&mut self, value: $ty) { self.sizing.$field $(.$index)? = value; }
            )*
        }
    };
}

#[cfg(feature = "python")]
sizing_fields! {
    sizing_mode, set_sizing_mode: String = mode;
    account_weight, set_account_weight: f64 = weight;
    reference_price, set_reference_price: Option<f64> = price;
    unit_multiplier, set_unit_multiplier: Option<f64> = multiplier;
    min_quantity, set_min_quantity: Option<f64> = minimum;
    equity, set_equity: f64 = values.0;
    raw_quantity, set_raw_quantity: Option<f64> = values.1;
    target_quantity, set_target_quantity: Option<f64> = values.2;
    current_quantity, set_current_quantity: Option<f64> = values.3;
    quantity_step, set_quantity_step: Option<f64> = values.4;
    unit_notional, set_unit_notional: Option<f64> = values.5;
    target_notional, set_target_notional: Option<f64> = values.6;
    min_notional, set_min_notional: Option<f64> = values.7;
}

pub(in crate::runtime) fn sizing_reason<'a>(
    broker: &str,
    code: &'a str,
) -> std::borrow::Cow<'a, str> {
    match code {
        "MISSING_QUANTITY_STEP" | "PURE_REDUCE_BELOW_MIN_NOTIONAL" | "BELOW_MIN_NOTIONAL" => {
            format!("{}.SIZING.{code}", broker.to_ascii_uppercase()).into()
        }
        _ => code.into(),
    }
}

pub(in crate::runtime) fn sizing_row(
    symbol: &str,
    size: &Sizing,
    conversion: Option<&Conversion>,
    broker: &str,
) -> Value {
    let (equity, raw, target, current, step, unit, value, minimum, reason) = size.values;
    json!({
        "symbol":symbol, "sizing_mode":size.mode, "account_weight":number_value(size.weight),
        "equity":number_value(equity), "reference_price":number(size.price),
        "unit_multiplier":number(size.multiplier), "unit_notional":number(unit),
        "target_notional":number(value), "raw_quantity":number(raw), "target_quantity":number(target),
        "current_quantity":number(current), "quantity_step":number(step), "min_quantity":number(size.minimum),
        "min_notional":number(minimum), "reason_code":sizing_reason(broker, reason),
        "status":if target.is_some() {"SIZED"} else {"UNAVAILABLE"},
        "value_conversion":conversion.filter(|_| target.is_some()).map(snapshot::conversion)
    })
}

pub(super) fn result(run: &Run, summary: Summary) -> crate::runtime::Result<Value> {
    let mut result = {
        let assets = run.snapshot.lock().unwrap();
        let (header, rows) = &assets.0;
        let mut result = summary_fields(&summary, rows.is_empty());
        result["account_assets"] = if summary.unavailable {
            snapshot::assets(
                &snapshot::unavailable(run.control.clock.now()),
                std::iter::empty(),
            )
        } else {
            snapshot::assets(
                header,
                rows.iter().map(|p| snapshot::position(p, false, None)),
            )
        };
        result
    };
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
            super::planning::algorithm(run, symbol)?["method"].clone()
        };
        fields["first_tick"] = Value::Null;
        fields["memory"] = json!({});
        if let Some(s) = strategy {
            if let Some(initial) = &s.initial {
                fields["first_tick"] = initial.payload();
            }
            #[cfg(feature = "python")]
            {
                fields["memory"] = Python::attach(|py| {
                    let serialize = py
                        .import("axile.shared.serialization")?
                        .getattr("to_payload")?;
                    payload(&serialize.call1((&s.memory,))?)
                })?;
            }
            if let Some((id, status)) = &s.option {
                fields["memory"]["option_action"] = json!({"order_ref":id,"final_status":status});
            }
            if let Some(reference) = s.reference.as_ref() {
                if reference.reference_price() != 0.
                    && !s.initial.as_ref().is_some_and(|q| q.book_valid())
                {
                    result["replay_reference_quotes"][symbol] = json!({"price": reference.reference_price(), "timestamp": reference.timestamp});
                }
            }
        }
        let broker = &run.session.identity.broker_type;
        fields["sizing"] = if let Some(rejection) = strategy.and_then(|s| s.rejection.as_ref()) {
            sizing_row(symbol, rejection, None, broker)
        } else if let Some(size) = sizing {
            sizing_row(
                symbol,
                &size,
                strategy.and_then(|s| s.conversion.as_deref()),
                broker,
            )
        } else {
            Value::Null
        };
        result["symbol_results"][symbol] = fields;
    }
    Ok(result)
}
