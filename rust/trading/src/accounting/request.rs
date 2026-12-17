//! 执行计划的输入快照。账户与算法插件对象在边界实例化，目标顺序沿用调用方顺序。
use super::{copy_fields, facts::snapshot, optional_fields};
use axile_accounting::{
    engine,
    execution::Evidence,
    recovery::{Basis, Review},
    resident::LedgerResult,
};
use pyo3::{exceptions::PyValueError, prelude::*, types::PyDict};
use std::collections::{BTreeMap, HashSet};

const DEFAULT_TIMEOUT: i64 = 180;
const PLUGINS: &str = "axile.executor.request";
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
fn mapping<'py>(py: Python<'py>, values: &Targets) -> PyResult<Bound<'py, PyDict>> {
    let result = PyDict::new(py);
    for (symbol, qty) in values {
        result.set_item(symbol, qty)?;
    }
    Ok(result)
}

#[pyclass(
    frozen,
    name = "StandardInput",
    module = "axile.server._native._trading"
)]
pub(super) struct PyInput {
    #[pyo3(get)]
    channel_type: String,
    account_config: Py<PyAny>,
    curr_target: Targets,
    #[pyo3(get)]
    target_mode: String,
    last_target: Targets,
    algorithm: Py<PyDict>,
    symbol_algorithms: Py<PyDict>,
    product_algorithms: Py<PyDict>,
    trade_rules: Py<PyDict>,
    futures_close_policy: Py<PyAny>,
    #[pyo3(get)]
    forbidden_symbols: Vec<String>,
    #[pyo3(get)]
    risk_symbols: Vec<String>,
    #[pyo3(get)]
    feishu_key: Option<String>,
    #[pyo3(get)]
    execution_notification_code: Option<String>,
    feishu_account: Py<PyDict>,
    #[pyo3(get)]
    execution_timeout: i64,
    #[pyo3(get)]
    close_all_positions: bool,
    #[pyo3(get)]
    require_portfolio_positions: bool,
    #[pyo3(get)]
    portfolio_closed_symbols: Vec<String>,
    #[pyo3(get)]
    server_notification: bool,
    pending_positions: Targets,
    #[pyo3(get)]
    pending_order_terminals: Vec<RecoveryGroup>,
    audit: Option<Py<PyDict>>,
    gm_session: Option<Py<PyDict>>,
}

impl PyInput {
    pub(super) fn recovery_flags(&self) -> (bool, bool) {
        (
            !self.pending_order_terminals.is_empty(),
            !self.pending_positions.is_empty(),
        )
    }
}

#[derive(FromPyObject)]
pub(super) enum StartRequest {
    #[pyo3(transparent)]
    Account(Py<PyInput>),
    #[pyo3(transparent)]
    Simulation(Targets),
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

impl StartRequest {
    pub(super) fn start(self, py: Python<'_>) -> PyResult<engine::Start> {
        Ok(match self {
            Self::Account(input) => {
                let input = input.get();
                let targets: engine::Input = (
                    input.curr_target.clone(),
                    input.last_target.iter().map(|(s, _)| s.clone()).collect(),
                    input.portfolio_closed_symbols.iter().cloned().collect(),
                    input.forbidden_symbols.iter().cloned().collect(),
                    input.risk_symbols.iter().cloned().collect(),
                    products(
                        py,
                        &input.channel_type,
                        !input.forbidden_symbols.is_empty() || !input.risk_symbols.is_empty(),
                    )?,
                );
                engine::Start {
                    targets: targets.into(),
                    positions: input.pending_positions.iter().cloned().collect(),
                    reviews: input
                        .pending_order_terminals
                        .iter()
                        .map(RecoveryGroup::review)
                        .collect::<LedgerResult<_>>()
                        .map_err(super::ledger::error)?,
                    clearing: input.close_all_positions,
                }
            }
            Self::Simulation(current) => engine::Start {
                targets: (
                    current,
                    vec![],
                    Default::default(),
                    Default::default(),
                    Default::default(),
                    vec![],
                )
                    .into(),
                ..Default::default()
            },
        })
    }
}

snapshot! { PyInput {} [channel_type,account_config,curr_target,target_mode,last_target,algorithm,symbol_algorithms,product_algorithms,trade_rules,futures_close_policy,forbidden_symbols,risk_symbols,feishu_key,execution_notification_code,feishu_account,execution_timeout,
    close_all_positions, require_portfolio_positions, portfolio_closed_symbols,
    server_notification, pending_positions, pending_order_terminals, audit, gm_session]
    #[classattr]
    const DEFAULT_EXECUTION_TIMEOUT_SECONDS: i64 = DEFAULT_TIMEOUT;
    #[new]
    #[allow(clippy::too_many_arguments)]
    #[pyo3(signature=(*,channel_type,account_config,curr_target,target_mode="weight",last_target=None,algorithm=None,symbol_algorithms=None,product_algorithms=None,trade_rules=None,futures_close_policy=None,forbidden_symbols=None,risk_symbols=None,feishu_key=None,execution_notification_code=None,feishu_account=None,execution_timeout=DEFAULT_TIMEOUT,
        close_all_positions=false, require_portfolio_positions=false, portfolio_closed_symbols=None,
        server_notification=false, pending_positions=None, pending_order_terminals=None, audit=None, gm_session=None))]
    fn new(
        py: Python<'_>,
        channel_type: String,
        account_config: &Bound<'_, PyAny>,
        curr_target: &Bound<'_, PyDict>,
        target_mode: &str,
        last_target: Option<&Bound<'_, PyDict>>,
        algorithm: Option<&Bound<'_, PyDict>>,
        symbol_algorithms: Option<&Bound<'_, PyDict>>,
        product_algorithms: Option<&Bound<'_, PyDict>>,
        trade_rules: Option<&Bound<'_, PyDict>>,
        futures_close_policy: Option<&Bound<'_, PyAny>>,
        forbidden_symbols: Option<Vec<String>>,
        risk_symbols: Option<Vec<String>>,
        feishu_key: Option<String>,
        execution_notification_code: Option<String>,
        feishu_account: Option<&Bound<'_, PyDict>>,
        execution_timeout: i64,
        close_all_positions: bool,
        require_portfolio_positions: bool,
        portfolio_closed_symbols: Option<Vec<String>>,
        server_notification: bool,
        pending_positions: Option<&Bound<'_, PyDict>>,
        pending_order_terminals: Option<Vec<RecoveryGroup>>,
        audit: Option<&Bound<'_, PyDict>>,
        gm_session: Option<&Bound<'_, PyDict>>,
    ) -> PyResult<Self> {
        if !matches!(target_mode, "weight" | "quantity") {
            return Err(PyValueError::new_err("目标口径必须为 weight 或 quantity"));
        }
        if account_config.hasattr("channel_type")? {
            let actual = account_config.getattr("channel_type")?;
            if !actual.eq(&channel_type)? {
                return Err(PyValueError::new_err(format!(
                    "账户配置渠道类型({actual}) 与指定渠道类型({channel_type})不匹配"
                )));
            }
        }
        let clone = py.import("copy")?.getattr("deepcopy")?;
        let account_config = clone.call1((account_config,))?.unbind();
        let futures_close_policy = match futures_close_policy {
            Some(policy) => clone.call1((policy,))?.unbind(),
            None => py
                .import("axile.executor.futures_close_policy")?
                .getattr("FuturesClosePolicy")?
                .call0()?
                .unbind(),
        };
        let algorithm: Py<PyDict> = match algorithm {
            Some(d) => copy_fields(py, Some(d))?,
            None => py
                .import(PLUGINS)?
                .call_method0("_get_default_algorithm")?
                .extract()?,
        };
        let defaults = algorithm.bind(py);
        if !defaults.contains("method")? {
            defaults.set_item("method", "SINGLE-MAKER")?;
        }
        if !defaults.contains("params")? {
            defaults.set_item("params", PyDict::new(py))?;
        }
        let mut symbols = copy_fields(py, symbol_algorithms)?;
        let mut products = copy_fields(py, product_algorithms)?;
        if !symbols.bind(py).is_empty() || !products.bind(py).is_empty() {
            (symbols, products) = py
                .import(PLUGINS)?
                .call_method1(
                    "normalize_overrides",
                    (&channel_type, &algorithm, &symbols, &products),
                )?
                .extract()?;
        }
        let mut pending = Vec::new();
        if let Some(positions) = pending_positions {
            for (key, value) in positions.iter() {
                let amount = value.extract::<f64>()?;
                if value.is_instance_of::<pyo3::types::PyBool>() || !amount.is_finite() {
                    return Err(PyValueError::new_err("待核对持仓证据无效"));
                }
                pending.push((key.extract()?, amount));
            }
        }
        Ok(Self {
            channel_type,
            account_config,
            curr_target: targets(curr_target)?,
            target_mode: target_mode.into(),
            last_target: last_target.map(targets).transpose()?.unwrap_or_default(),
            algorithm,
            symbol_algorithms: symbols,
            product_algorithms: products,
            trade_rules: copy_fields(py, trade_rules)?,
            futures_close_policy,
            forbidden_symbols: forbidden_symbols.unwrap_or_default(),
            risk_symbols: risk_symbols.unwrap_or_default(),
            feishu_key,
            execution_notification_code,
            feishu_account: copy_fields(py, feishu_account)?,
            execution_timeout,
            close_all_positions,
            require_portfolio_positions,
            portfolio_closed_symbols: portfolio_closed_symbols.unwrap_or_default(),
            server_notification,
            pending_positions: pending,
            pending_order_terminals: pending_order_terminals.unwrap_or_default(),
            audit: optional_fields(py, audit)?,
            gm_session: optional_fields(py, gm_session)?,
        })
    }
    #[staticmethod]
    #[pyo3(signature=(input_dict,channel_type=None))]
    fn from_dict(
        py: Python<'_>,
        input_dict: &Bound<'_, PyDict>,
        channel_type: Option<&str>,
    ) -> PyResult<Py<Self>> {
        py.import(PLUGINS)?
            .call_method1("parse_request", (input_dict, channel_type))?
            .extract().map_err(Into::into)
    }
    fn to_dict(slf: &Bound<'_, Self>) -> PyResult<Py<PyDict>> {
        slf.py()
            .import(PLUGINS)?
            .call_method1("request_dict", (slf,))?
            .extract().map_err(Into::into)
    }
    #[getter]
    fn curr_target<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        mapping(py, &self.curr_target)
    }
    #[getter]
    fn last_target<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        mapping(py, &self.last_target)
    }
    #[getter]
    fn account_config(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        Ok(py
            .import("copy")?
            .call_method1("deepcopy", (&self.account_config,))?
            .unbind())
    }
    #[getter]
    fn futures_close_policy(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        Ok(py
            .import("copy")?
            .call_method1("deepcopy", (&self.futures_close_policy,))?
            .unbind())
    }
    #[getter]
    fn algorithm(&self, py: Python<'_>) -> PyResult<Py<PyDict>> {
        copy_fields(py, Some(self.algorithm.bind(py)))
    }
    #[getter]
    fn symbol_algorithms(&self, py: Python<'_>) -> PyResult<Py<PyDict>> {
        copy_fields(py, Some(self.symbol_algorithms.bind(py)))
    }
    #[getter]
    fn product_algorithms(&self, py: Python<'_>) -> PyResult<Py<PyDict>> {
        copy_fields(py, Some(self.product_algorithms.bind(py)))
    }
    #[getter]
    fn trade_rules(&self, py: Python<'_>) -> PyResult<Py<PyDict>> {
        copy_fields(py, Some(self.trade_rules.bind(py)))
    }
    #[getter]
    fn feishu_account(&self, py: Python<'_>) -> PyResult<Py<PyDict>> {
        copy_fields(py, Some(self.feishu_account.bind(py)))
    }
    #[getter]
    fn pending_positions<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        mapping(py, &self.pending_positions)
    }
    #[getter]
    fn audit(&self, py: Python<'_>) -> PyResult<Option<Py<PyDict>>> {
        optional_fields(py, self.audit.as_ref().map(|v| v.bind(py)))
    }
    #[getter]
    fn gm_session(&self, py: Python<'_>) -> PyResult<Option<Py<PyDict>>> {
        optional_fields(py, self.gm_session.as_ref().map(|v| v.bind(py)))
    }
    fn matches_symbol_control(
        &self,
        py: Python<'_>,
        symbol: &str,
        codes: Vec<String>,
    ) -> PyResult<bool> {
        matches_symbol_control(py,&self.channel_type,symbol,codes)
    }
    fn get_symbol_algorithm(&self, py: Python<'_>, symbol: &str) -> PyResult<Py<PyDict>> {
        if let Some(config) = self.symbol_algorithms.bind(py).get_item(symbol)? {
            return copy_fields(py, Some(config.cast::<PyDict>()?));
        }
        let products = self.product_algorithms.bind(py);
        if !products.is_empty() {
            let key = py
                .import(PLUGINS)?
                .call_method1("product_key", (&self.channel_type, symbol))?;
            if let Some(config) = products.get_item(key)? {
                return copy_fields(py, Some(config.cast::<PyDict>()?));
            }
        }
        self.algorithm(py)
    }
    fn get_resolved_symbol_algorithm(&self, py: Python<'_>, symbol: &str) -> PyResult<Py<PyDict>> {
        py.import(PLUGINS)?
            .call_method1("resolve_params", (self.get_symbol_algorithm(py, symbol)?,))?
            .extract().map_err(Into::into)
    }
}
