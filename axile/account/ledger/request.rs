//! 仅提取交易引擎需要的目标与限制。
use axile_accounting::engine;
use pyo3::{exceptions::PyValueError, prelude::*, types::PyDict};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

type Targets = Vec<(String, f64)>;

fn targets(fields: &Bound<'_, PyDict>) -> PyResult<Targets> {
    fields
        .iter()
        .map(|(s, q)| Ok((s.extract()?, q.extract()?)))
        .collect()
}

#[pyfunction]
#[pyo3(signature=(target,held,forbidden_symbols,risk_symbols,broker_type=""))]
pub(super) fn position_targets<'py>(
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
        matches!(broker_type, "ctp" | "tq"),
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
        .start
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
        matches!(broker_type.as_str(), "ctp" | "tq"),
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
    market: Market,
    symbols: Vec<String>,
) -> PyResult<engine::Deadlines> {
    deadlines(market, symbols).map_err(PyValueError::new_err)
}

pub(crate) fn deadlines(market: Market, symbols: Vec<String>) -> Result<engine::Deadlines, String> {
    let (broker_type, open, midnight, now, end) = market;
    if !open {
        return Ok(HashMap::new());
    }
    if !matches!(broker_type.as_str(), "ctp" | "tq") {
        return Ok(symbols.into_iter().map(|s| (s, end)).collect());
    }
    let mut allowed = HashMap::new();
    for symbol in symbols {
        let unknown = || format!("{symbol} 未配置合约交易时段");
        // 风控范围可以写品种代码，报单窗口只接受带月份的合约。
        let local = symbol.rsplit('.').next().unwrap_or_default();
        axile_accounting::futures::contract_prefix(local).ok_or_else(unknown)?;
        let (_, _, windows) =
            axile_accounting::china_futures::scope(&symbol).ok_or_else(unknown)?;
        if let Some(stop) = windows
            .iter()
            .find_map(|&(start, end)| engine::session_end(start, end, now))
        {
            let close = midnight + i64::from(stop) * 60;
            allowed.insert(symbol, Some(close));
        }
    }
    Ok(allowed)
}

#[pyclass]
pub(crate) struct PreparedExecution {
    start: Option<engine::Start>,
    deadlines: Arc<engine::Deadlines>,
    #[pyo3(get)]
    pub(crate) all_closed: bool,
}

#[pymethods]
impl PreparedExecution {
    pub(super) fn allows(&self, symbol: &str, now: f64) -> bool {
        self.deadlines
            .get(symbol)
            .is_some_and(|end| end.is_none_or(|t| now < t as f64))
    }
    #[getter]
    pub(crate) fn closed_symbols(&self) -> Vec<String> {
        self.start
            .as_ref()
            .map(|s| s.targets.closed_symbols())
            .unwrap_or_default()
    }
}

#[pyfunction]
pub(crate) fn prepare_execution(
    request: &Bound<'_, PyAny>,
    market: Market,
) -> PyResult<PreparedExecution> {
    let start = execution_inputs(request)?;
    let held = request
        .getattr("book")?
        .extract::<PyRef<super::ledger::PyLedger>>()?
        .0
        .held_symbols()
        .map_err(super::ledger::error)?;
    prepare(start, held, market)
}

pub(crate) fn prepare_plan(
    book: &super::PyLedger,
    facts: &serde_json::Value,
    clearing: bool,
    market: Market,
) -> PyResult<PreparedExecution> {
    let current = facts["curr_target"]
        .as_object()
        .unwrap()
        .iter()
        .map(|(symbol, quantity)| (symbol.clone(), quantity.as_f64().unwrap()))
        .collect();
    let previous = facts["last_target"]
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect();
    let codes = |field: &str| {
        facts[field]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_owned())
            .collect()
    };
    let inputs: engine::Input = (
        current,
        previous,
        codes("portfolio_closed_symbols"),
        codes("forbidden_symbols"),
        codes("risk_symbols"),
        matches!(facts["broker_type"].as_str(), Some("ctp" | "tq")),
    );
    let held = book.0.held_symbols().map_err(super::ledger::error)?;
    prepare(
        engine::Start {
            targets: inputs.into(),
            clearing,
        },
        held,
        market,
    )
}

fn prepare(
    mut start: engine::Start,
    held: HashSet<String>,
    market: Market,
) -> PyResult<PreparedExecution> {
    let rows = start.targets.candidates(&held, |_| true);
    let symbols = rows.iter().filter(|r| !r.3).map(|r| r.0.clone()).collect();
    let deadlines = Arc::new(product_deadlines(market, symbols)?);
    let all_closed = !rows.is_empty() && deadlines.is_empty();
    start.targets.restrict(deadlines.clone(), rows);
    Ok(PreparedExecution {
        start: Some(start),
        deadlines,
        all_closed,
    })
}
