//! Python 公开快照类型和插件发现接口。执行请求统一由 C ABI 宿主处理。
pub(in crate::bindings) mod sizing;
#[cfg(feature = "simulation")]
mod standalone;

use crate::bindings::ledger::facts::{self, PyQuantities};
use axile_accounting::{conclusion, engine};
use pyo3::{
    exceptions::PyValueError,
    prelude::*,
    types::{PyBool, PyDict},
};
use serde_json::Value;
use std::collections::HashSet;

#[pyclass(frozen, get_all, module = "axile.shared._native._trading")]
struct StockSession {
    phase: String,
    trading_day: chrono::NaiveDate,
}
#[pymethods]
impl StockSession {
    #[new]
    fn new(phase: String, trading_day: chrono::NaiveDate) -> Self {
        Self { phase, trading_day }
    }
}

#[pyclass(frozen, name = "OrderState", module = "axile.shared._native._trading")]
pub(super) struct PyOrderState {
    row: (Vec<String>, String, f64, f64, f64, f64, f64),
}

facts::view! { PyOrderState {
    ids: Vec<String> = (0),
    status: str = (1),
    quantity: f64 = (2),
    filled_quantity: f64 = (3),
    pending: f64 = (4),
    price: f64 = (5),
    initial_price: f64 = (6),
}
    #[new]
    fn new(
        ids: Vec<String>, status: String, quantity: f64, filled: f64,
        pending: f64, price: f64, initial: f64,
    ) -> Self {
        Self { row: (ids, status, quantity, filled, pending, price, initial) }
    }
    #[getter]
    fn filled(&self) -> bool {
        self.row.1 == "filled"
    }
}

#[pyclass(frozen, name = "Progress", module = "axile.shared._native._trading")]
pub(super) struct PyProgress {
    pub row: engine::PositionView,
}

// 持仓和可用量取自同一轮计算。只读进度时无须构造单独的持仓对象。
facts::view! { PyProgress {
    setup: (f64, f64, f64, bool, bool, bool) = (1),
    filled: f64 = (2,0),
    pending: f64 = (2,1),
    remaining: f64 = (2,2),
    available: f64 = (2,3),
    finished: bool = (2,4),
}
    #[new]
    fn new(
        setup: (f64, f64, f64, bool, bool, bool),
        values: (f64, f64, f64, f64, bool),
        position: Option<(f64, f64, f64, f64, f64)>,
    ) -> Self {
        Self { row: (position, setup, values) }
    }
    #[getter]
    fn position(&self) -> Option<PyQuantities> {
        self.row.0.map(|row| PyQuantities { row })
    }
}

#[pyfunction]
fn futures_scope(symbol: &str) -> Option<String> {
    axile_accounting::engine::futures_scope(symbol)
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
    let futures = forbidden_symbols
        .iter()
        .chain(&risk_symbols)
        .any(|s| s.contains('.'))
        && py
            .detach(|| crate::broker_registry::product_controls(broker_type))
            .map_err(crate::bindings::error::to_py)?;
    let plan = engine::Targets::from((
        current,
        HashSet::new(),
        forbidden_symbols.into_iter().collect(),
        risk_symbols.into_iter().collect(),
        futures,
    ));
    let result = PyDict::new(py);
    for (symbol, weight, ..) in plan.candidates(&held, |_| true) {
        result.set_item(symbol, weight)?;
    }
    Ok(result)
}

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

#[pyfunction]
fn plugin_adapter(path: std::path::PathBuf) {
    axile_core::runtime::execution::native::set_adapter(path);
}
#[pyfunction]
fn plugin_paths(paths: Vec<std::path::PathBuf>) {
    axile_core::runtime::execution::native::set_paths(paths);
}
#[pyfunction]
fn resolve_native(config: &str, broker: &str, model: &str) -> PyResult<Option<String>> {
    let config: Value =
        serde_json::from_str(config).map_err(|e| PyValueError::new_err(e.to_string()))?;
    let plan = axile_core::runtime::execution::native::Batch::default()
        .resolve(&config, broker, model)
        .map_err(|e| PyValueError::new_err(e.message))?;
    Ok(plan.map(|plan| String::from_utf8_lossy(&plan.params).into_owned()))
}
#[pyfunction(signature=(broker=None,model=""))]
fn plugin_catalog(py: Python<'_>, broker: Option<&str>, model: &str) -> PyResult<Py<PyAny>> {
    let docs = axile_core::runtime::execution::native::catalog(broker.map(|b| (b, model)))
        .map_err(|e| PyValueError::new_err(e.message))?;
    axile_storage::python::json_to_py(py, &Value::Array(docs))
}

pub(in crate::bindings) fn register(
    m: &pyo3::Bound<'_, pyo3::types::PyModule>,
) -> pyo3::PyResult<()> {
    m.add_function(wrap_pyfunction!(plugin_adapter, m)?)?;
    m.add_function(wrap_pyfunction!(plugin_paths, m)?)?;
    m.add_function(wrap_pyfunction!(resolve_native, m)?)?;
    m.add_function(wrap_pyfunction!(plugin_catalog, m)?)?;
    m.add_function(wrap_pyfunction!(execution_outcome, m)?)?;
    m.add_function(wrap_pyfunction!(is_success_status, m)?)?;
    m.add_function(wrap_pyfunction!(position_targets, m)?)?;
    #[cfg(feature = "simulation")]
    m.add_class::<standalone::StandaloneExecution>()?;
    m.add_class::<PyOrderState>()?;
    m.add_class::<PyProgress>()?;
    m.add_function(wrap_pyfunction!(futures_scope, m)?)?;
    m.add_class::<StockSession>()?;
    m.add_class::<sizing::TargetSizingDecision>()?;
    Ok(())
}

#[cfg(feature = "simulation")]
fn direct_order(
    side: &str,
    quantity: f64,
    price: f64,
    market: bool,
) -> PyResult<engine::OrderRequest> {
    use engine::{OrderPrice, OrderSide::*};
    let side = match side {
        "BUY_OPEN" => BuyOpen,
        "SELL_OPEN" => SellOpen,
        "BUY_CLOSE" => BuyClose,
        "SELL_CLOSE" => SellClose,
        _ => return Err(PyValueError::new_err("必须明确买卖和开平")),
    };
    let price = if market {
        OrderPrice::Market { reference: price }
    } else {
        OrderPrice::Limit(price)
    };
    Ok(engine::OrderRequest {
        side,
        quantity,
        price,
    })
}
