//! 仅提取交易引擎需要的目标与限制。
use axile_accounting::engine;
use pyo3::{exceptions::PyValueError, prelude::*, types::PyDict};
use std::collections::HashSet;
use crate::runtime::execution::planning;

type Targets = Vec<(String, f64)>;

fn targets(fields: &Bound<'_, PyDict>) -> PyResult<Targets> {
    fields
        .iter()
        .map(|(s, q)| Ok((s.extract()?, q.extract()?)))
        .collect()
}

fn session(py: Python<'_>, broker: &str) -> PyResult<String> {
    py.import("axile.brokers.registry")?.call_method1("schedule_kind", (broker,))?.extract()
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
    let current = target.map(targets).transpose()?.unwrap_or_default();
    let plan = engine::Targets::from((
        current,
        vec![],
        HashSet::new(),
        forbidden_symbols.into_iter().collect(),
        risk_symbols.into_iter().collect(),
        session(py, broker_type)? == "cn_futures",
    ));
    let result = PyDict::new(py);
    for (symbol, weight, ..) in plan.candidates(&held, |_| true) {
        result.set_item(symbol, weight)?;
    }
    Ok(result)
}

pub(super) fn start(request: &Bound<'_, PyAny>) -> PyResult<engine::Start> {
    if request.is_instance_of::<pyo3::types::PyList>() {
        let current: Targets = request.extract()?;
        return Ok(engine::Start {
            targets: (
                current,
                vec![],
                HashSet::new(),
                HashSet::new(),
                HashSet::new(),
                false,
            )
                .into(),
            ..Default::default()
        });
    }
    request
        .extract::<PyRefMut<PreparedExecution>>()?
        .0.start
        .take()
        .ok_or_else(|| PyValueError::new_err("本轮计划已启动"))
}

fn execution_inputs(request: &Bound<'_, PyAny>) -> PyResult<engine::Start> {
    let target = request.getattr("target")?;
    let account = request.getattr("config")?;
    let forbidden: Vec<String> = request.getattr("forbidden_symbols")?.extract()?;
    let risk: Vec<String> = request.getattr("risk_symbols")?.extract()?;
    let broker_type: String = account.getattr("broker_type")?.extract()?;
    let current = targets(target.getattr("targets")?.cast::<PyDict>()?)?;
    let previous = request
        .getattr("last_target")?
        .cast::<PyDict>()?
        .keys()
        .extract::<Vec<String>>()?;
    let closed: Vec<String> = target.getattr("closed_symbols")?.extract()?;
    let inputs: engine::Input = (
        current,
        previous,
        closed.into_iter().collect(),
        forbidden.into_iter().collect(),
        risk.into_iter().collect(),
        session(request.py(), &broker_type)? == "cn_futures",
    );
    Ok(engine::Start {
        targets: inputs.into(),
        clearing: request.getattr("close_all_positions")?.extract()?,
    })
}

/// 市场日历由入口一次判定，品种窗口按上海本地分钟匹配。
type Market = (String, bool, i64, u16, Option<i64>);

#[pyfunction]
pub(super) fn product_deadlines(
    py: Python<'_>,
    mut market: Market,
    symbols: Vec<String>,
) -> PyResult<engine::Deadlines> {
    market.0 = session(py, &market.0)?;
    planning::deadlines(market, symbols).map_err(PyValueError::new_err)
}

#[pyclass]
pub(crate) struct PreparedExecution(planning::PreparedExecution);
#[pymethods]
impl PreparedExecution {
    #[getter] fn all_closed(&self)->bool{self.0.all_closed}
    #[getter] fn closed_symbols(&self)->Vec<String>{self.0.closed_symbols()}
    fn allows(&self,symbol:&str,now:f64)->bool{self.0.deadlines.get(symbol).is_some_and(|end|end.is_none_or(|t|now<t as f64))}
}
#[pyfunction]
pub(crate) fn prepare_execution(
    request: &Bound<'_, PyAny>,
    mut market: Market,
) -> PyResult<PreparedExecution> {
    market.0 = session(request.py(), &market.0)?;
    let start = execution_inputs(request)?;
    let held = request
        .getattr("book")?
        .extract::<PyRef<super::Ledger>>()?
        .lock()
        .held_symbols()
        .map_err(super::ledger::error)?;
    Ok(PreparedExecution(planning::prepare(start,held,market)?))
}

