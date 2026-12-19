//! 仅提取交易引擎需要的目标、限制与恢复证据。
use axile_accounting::{
    engine,
    execution::Evidence,
    recovery::{Basis, Review},
    resident::LedgerResult,
};
use pyo3::{exceptions::PyValueError, prelude::*, types::PyDict};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

type Targets = Vec<(String, f64)>;

// 检查点与柜台终态只提供恢复证据，不构造实时委托或补造观测时间。
#[derive(Clone, FromPyObject, IntoPyObject)]
#[pyo3(from_item_all)]
struct CheckpointOrder {
    symbol: String,
    order_id: String,
    direction: String,
    volume: f64,
    filled_volume: f64,
    status: String,
    order_type: String,
    price: f64,
}

#[derive(Clone, FromPyObject, IntoPyObject)]
#[pyo3(from_item_all)]
struct Checkpoint {
    start_volume: Option<f64>,
    orders: Option<Vec<CheckpointOrder>>,
}

impl Checkpoint {
    fn basis(start: Option<f64>, orders: &Option<Vec<CheckpointOrder>>) -> Basis {
        (
            start,
            orders
                .iter()
                .flatten()
                .map(|o| {
                    (
                        o.symbol.clone(),
                        o.order_id.clone(),
                        o.direction.clone(),
                        o.volume,
                        o.filled_volume,
                        o.status.clone(),
                    )
                })
                .collect(),
        )
    }
}

#[derive(Clone, FromPyObject, IntoPyObject)]
#[pyo3(from_item_all)]
struct Terminal {
    direction: String,
    volume: f64,
    filled_volume: f64,
    terminal_status: String,
}

#[derive(Clone, FromPyObject, IntoPyObject)]
#[pyo3(from_item_all)]
struct RecoveryGroup {
    execution_id: String,
    symbol: String,
    algorithm: String,
    start_volume: Option<f64>,
    orders: Option<Vec<CheckpointOrder>>,
    pending: BTreeMap<String, Option<Terminal>>,
    #[pyo3(default)]
    terminal_cursor: u64,
    #[pyo3(default)]
    recorded_position: Option<Checkpoint>,
}

impl RecoveryGroup {
    fn review(&self) -> LedgerResult<Review> {
        let pending = self
            .pending
            .iter()
            .map(|(id, terminal)| {
                let evidence: Option<Evidence> = terminal.as_ref().map(|row| {
                    (
                        self.symbol.clone(),
                        id.clone(),
                        row.direction.rsplit('.').next().unwrap().to_owned(),
                        row.volume,
                        row.filled_volume,
                        row.terminal_status.clone(),
                    )
                });
                (id.clone(), evidence)
            })
            .collect();
        Review::new(
            (
                self.execution_id.clone(),
                self.algorithm.clone(),
                self.symbol.clone(),
                self.terminal_cursor,
            ),
            Checkpoint::basis(self.start_volume, &self.orders),
            self.recorded_position
                .as_ref()
                .map(|r| Checkpoint::basis(r.start_volume, &r.orders)),
            pending,
        )
    }
}

fn targets(fields: &Bound<'_, PyDict>) -> PyResult<Targets> {
    fields
        .iter()
        .map(|(s, q)| Ok((s.extract()?, q.extract()?)))
        .collect()
}
// 只读取渠道提供的产品目录，匹配及优先级均由 Targets 决定。
fn products(py: Python<'_>, channel: &str, controlled: bool) -> PyResult<Vec<(String, String)>> {
    if !controlled || !matches!(channel, "ctp" | "tq") {
        return Ok(vec![]);
    }
    py.import("axile.common.china_futures")?
        .getattr("FUTURES_PRODUCTS")?
        .extract()
}

#[pyfunction]
#[pyo3(signature=(target,held,forbidden_symbols,risk_symbols,channel=""))]
pub(super) fn position_targets<'py>(
    py: Python<'py>,
    target: Option<&Bound<'py, PyDict>>,
    held: HashSet<String>,
    forbidden_symbols: Vec<String>,
    risk_symbols: Vec<String>,
    channel: &str,
) -> PyResult<Bound<'py, PyDict>> {
    let products = products(
        py,
        channel,
        !forbidden_symbols.is_empty() || !risk_symbols.is_empty(),
    )?;
    let current = target.map(targets).transpose()?.unwrap_or_default();
    let plan = engine::Targets::from((
        current,
        vec![],
        HashSet::new(),
        forbidden_symbols.into_iter().collect(),
        risk_symbols.into_iter().collect(),
        products,
    ));
    let result = PyDict::new(py);
    for (symbol, weight, ..) in plan.candidates(&held, |_| true) {
        result.set_item(symbol, weight)?;
    }
    Ok(result)
}

#[pyfunction]
pub(super) fn matches_symbol_control(
    py: Python<'_>,
    channel: &str,
    symbol: &str,
    codes: Vec<String>,
) -> PyResult<bool> {
    let products = products(py, channel, !codes.is_empty())?;
    Ok(engine::Targets::matches(
        symbol,
        &codes.into_iter().collect(),
        &products,
    ))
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
                vec![],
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
    let products = products(
        request.py(),
        &account.getattr("trade_channel")?.extract::<String>()?,
        !forbidden.is_empty() || !risk.is_empty(),
    )?;
    let current = targets(target.getattr("targets")?.cast::<PyDict>()?)?;
    let previous = request
        .getattr("last_target")?
        .cast::<PyDict>()?
        .keys()
        .extract::<Vec<String>>()?;
    let closed: Vec<String> = target.getattr("closed_symbols")?.extract()?;
    let groups: Vec<RecoveryGroup> = request.getattr("pending_order_terminals")?.extract()?;
    let mut positions = axile_accounting::execution::Positions::new();
    for (key, value) in request
        .getattr("pending_positions")?
        .cast::<PyDict>()?
        .iter()
    {
        let amount = value.extract::<f64>()?;
        if value.is_instance_of::<pyo3::types::PyBool>() || !amount.is_finite() {
            return Err(PyValueError::new_err("待核对持仓证据无效"));
        }
        positions.insert(key.extract()?, amount);
    }
    let inputs: engine::Input = (
        current,
        previous,
        closed.into_iter().collect(),
        forbidden.into_iter().collect(),
        risk.into_iter().collect(),
        products,
    );
    Ok(engine::Start {
        targets: inputs.into(),
        positions,
        reviews: groups
            .iter()
            .map(RecoveryGroup::review)
            .collect::<LedgerResult<_>>()
            .map_err(super::ledger::error)?,
        clearing: request.getattr("close_all_positions")?.extract()?,
    })
}

/// 市场日历由入口一次判定，品种窗口按上海本地分钟匹配。
type Market = (String, bool, i64, u16, Option<i64>);

fn minute(time: &Bound<'_, PyAny>) -> PyResult<u16> {
    Ok(time.getattr("hour")?.extract::<u16>()? * 60 + time.getattr("minute")?.extract::<u16>()?)
}

#[pyfunction]
pub(super) fn product_deadlines(
    py: Python<'_>,
    market: Market,
    symbols: Vec<String>,
) -> PyResult<engine::Deadlines> {
    let (channel, open, midnight, now, end) = market;
    if !open {
        return Ok(HashMap::new());
    }
    if !matches!(channel.as_str(), "ctp" | "tq") {
        return Ok(symbols.into_iter().map(|s| (s, end)).collect());
    }
    let table = py
        .import("axile.common.china_futures")?
        .getattr("PRODUCT_SESSIONS")?;
    let products = products(py, &channel, true)?;
    let mut windows = HashMap::new();
    let mut allowed = HashMap::new();
    for symbol in symbols {
        let unknown = || PyValueError::new_err(format!("{symbol} 未配置合约交易时段"));
        // 风控范围可以写品种代码，报单窗口只接受带月份的合约。
        let local = symbol.rsplit('.').next().unwrap_or_default();
        axile_accounting::futures::contract_prefix(local).ok_or_else(unknown)?;
        let scope = engine::futures_scope(&symbol, &products).ok_or_else(unknown)?;
        if channel == "tq" && matches!(scope.as_str(), "GFEX.pd" | "GFEX.pt") {
            return Err(unknown());
        }
        if !windows.contains_key(&scope) {
            let mut close = None;
            for part in table
                .get_item(scope.split_once('.').ok_or_else(unknown)?)?
                .try_iter()?
            {
                let part = part?;
                let start = minute(&part.getattr("time_begin")?)?;
                let finish = minute(&part.getattr("time_end")?)?;
                if let Some(stop) = engine::session_end(start, finish, now) {
                    close = Some(midnight + i64::from(stop) * 60);
                    break;
                }
            }
            windows.insert(scope.clone(), close);
        }
        if let Some(close) = windows[&scope] {
            allowed.insert(symbol, Some(close));
        }
    }
    Ok(allowed)
}

#[pyclass]
pub(super) struct PreparedExecution {
    start: Option<engine::Start>,
    deadlines: Arc<engine::Deadlines>,
    #[pyo3(get)]
    all_closed: bool,
}

#[pymethods]
impl PreparedExecution {
    fn allows(&self, symbol: &str, now: f64) -> bool {
        self.deadlines
            .get(symbol)
            .is_some_and(|end| end.is_none_or(|t| now < t as f64))
    }
    #[getter]
    fn closed_symbols(&self) -> Vec<String> {
        self.start
            .as_ref()
            .map(|s| s.targets.closed_symbols())
            .unwrap_or_default()
    }
}

#[pyfunction]
pub(super) fn prepare_execution(
    request: &Bound<'_, PyAny>,
    market: Market,
) -> PyResult<PreparedExecution> {
    let mut start = execution_inputs(request)?;
    let held = request
        .getattr("book")?
        .extract::<PyRef<super::ledger::PyLedger>>()?
        .0
        .held_symbols()
        .map_err(super::ledger::error)?;
    let rows = start.targets.candidates(&held, |_| true);
    let symbols = rows.iter().filter(|r| !r.3).map(|r| r.0.clone()).collect();
    let deadlines = Arc::new(product_deadlines(request.py(), market, symbols)?);
    let all_closed = !rows.is_empty() && deadlines.is_empty();
    start.targets.restrict(deadlines.clone(), rows);
    Ok(PreparedExecution {
        start: Some(start),
        deadlines,
        all_closed,
    })
}
