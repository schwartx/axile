//! 执行算法的 Python 接口。策略只借用当前执行的账本、行情和额度。
mod algorithm;
mod algorithm_error;
mod context;
pub(in crate::bindings) mod sizing;
#[cfg(feature = "simulation")]
mod standalone;

use super::{driver::Leg, feed, pricing};
use crate::bindings::{
    ledger::{
        self, error,
        facts::{self, PyQuantities, PyTrade},
        views,
    },
    price,
};
use algorithm::{Callbacks, ResolvedAlgorithm};
use axile_accounting::{
    conclusion,
    engine::{self, Intent},
};
use pyo3::sync::PyOnceLock;
use pyo3::{
    exceptions::PyValueError,
    prelude::*,
    types::{PyBool, PyDict},
};
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex},
};

struct Algorithms {
    factory: Arc<Py<PyAny>>,
    cache: Mutex<HashMap<Value, Arc<ResolvedAlgorithm>>>,
    plans: Mutex<HashMap<String, (Arc<ResolvedAlgorithm>, Py<PyDict>)>>,
    rule_views: PyOnceLock<Py<PyDict>>,
    legs: Mutex<HashMap<u64, Py<context::Leg>>>,
    runner: PyOnceLock<Py<PyAny>>,
}

pub(crate) fn session(factory: Arc<Py<PyAny>>) -> Arc<dyn super::driver::Algorithms> {
    Arc::new(axile_core::runtime::execution::native::Router::new(
        Arc::new(Algorithms {
            factory,
            cache: Mutex::default(),
            plans: Mutex::default(),
            rule_views: PyOnceLock::new(),
            legs: Mutex::default(),
            runner: PyOnceLock::new(),
        }),
    ))
}

#[pyclass(frozen, name = "OrderState", module = "axile.shared._native._trading")]
pub(super) struct PyOrderState {
    pub row: engine::OrderView,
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
    #[getter]
    fn position(&self) -> Option<PyQuantities> {
        self.row.0.map(|row| PyQuantities { row })
    }
}

impl Callbacks {
    fn strategy_orders(&self, run: &str, leg: u64) -> PyResult<Vec<u64>> {
        self.engine
            .driver()
            .strategy_orders(&self.engine.ledger.lock(), run, leg)
            .map_err(error)
    }
    fn strategy_trades(&self, run: &str, leg: u64, handle: Option<u64>) -> PyResult<Vec<PyTrade>> {
        self.engine
            .driver()
            .strategy_trades(&self.engine.ledger.lock(), run, leg, handle)
            .map(views)
            .map_err(error)
    }
    fn strategy_order(&self, run: &str, leg: u64, handle: u64) -> PyResult<PyOrderState> {
        self.engine
            .driver()
            .strategy_order(&self.engine.ledger.lock(), run, leg, handle)
            .map(|row| PyOrderState { row })
            .map_err(error)
    }
    fn request_exercise(
        &self,
        run: &str,
        leg: u64,
        request: (String, u64, bool, f64),
        deadline: f64,
    ) -> PyResult<u64> {
        let (action, qty, check, interval) = request;
        self.engine
            .driver()
            .request(
                &mut self.engine.ledger.lock(),
                run,
                leg,
                Intent::Exercise(action, qty, check, interval),
                Some(deadline),
            )
            .map_err(error)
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
fn plugin_paths(paths: Vec<std::path::PathBuf>) {
    axile_core::runtime::execution::native::set_paths(paths);
}
#[pyfunction]
fn resolve_native(config: &str, broker: &str, model: &str) -> PyResult<Option<String>> {
    let config: Value =
        serde_json::from_str(config).map_err(|e| PyValueError::new_err(e.to_string()))?;
    let plan = axile_core::runtime::execution::native::Plan::resolve(&config, broker, model)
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
    m.add_class::<context::Leg>()?;
    m.add_class::<context::StockSession>()?;
    m.add_class::<sizing::TargetSizingDecision>()?;
    Ok(())
}
