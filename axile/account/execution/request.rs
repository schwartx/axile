//! 仅提取交易引擎需要的目标与限制。
use axile_accounting::engine;
use pyo3::{prelude::*, types::PyDict};
use std::collections::HashSet;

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
