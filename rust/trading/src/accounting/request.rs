//! 仅提取交易引擎需要的目标、限制与恢复证据。
use axile_accounting::{
    engine,
    execution::Evidence,
    recovery::{Basis, Review},
    resident::LedgerResult,
};
use pyo3::{exceptions::PyValueError, prelude::*, types::PyDict};
use std::collections::{BTreeMap, HashSet};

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
    let module = py.import("axile.executor.ctp_product_sessions")?;
    module
        .getattr("CTP_PRODUCT_SESSIONS")?
        .cast::<PyDict>()?
        .keys()
        .extract()
}

type Controls = (HashSet<String>, HashSet<String>, Vec<(String, String)>);

fn controls(
    py: Python<'_>,
    channel: &str,
    forbidden: Vec<String>,
    risk: Vec<String>,
) -> PyResult<Controls> {
    let products = products(py, channel, !forbidden.is_empty() || !risk.is_empty())?;
    Ok((
        forbidden.into_iter().collect(),
        risk.into_iter().collect(),
        products,
    ))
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
    let (forbidden, risk, products) = controls(py, channel, forbidden_symbols, risk_symbols)?;
    let current = target.map(targets).transpose()?.unwrap_or_default();
    let plan = engine::Targets::from((current, vec![], HashSet::new(), forbidden, risk, products));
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
    let target = request.getattr("target")?;
    let policy = request.getattr("policy")?;
    let forbidden: Vec<String> = request.getattr("forbidden_symbols")?.extract()?;
    let risk: Vec<String> = request.getattr("risk_symbols")?.extract()?;
    let (forbidden, risk, products) = controls(
        request.py(),
        &policy.getattr("channel_type")?.extract::<String>()?,
        forbidden,
        risk,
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
        forbidden,
        risk,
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
