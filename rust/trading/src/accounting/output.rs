//! 账户执行结论取自同一批品种结果，保留委托、成交和首笔行情的原生快照。
use super::{
    assets::PyAssets,
    copy_fields,
    facts::{snapshot, PyOrder, PyTrade},
    optional_fields,
    price::PyPrice,
    request::PyInput,
};
use axile_accounting::conclusion::{self, Evidence, CLOSED};
use pyo3::{
    prelude::*,
    types::{PyDict, PyList},
};
use std::collections::HashMap;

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

fn evidence(value: &Bound<'_, PyAny>) -> PyResult<Evidence> {
    let get = |key: &str| match value.cast::<PyDict>() {
        Ok(row) => row.get_item(key),
        Err(_) => value.getattr(key).map(Some).or_else(|err| {
            if err.is_instance_of::<pyo3::exceptions::PyAttributeError>(value.py()) {
                Ok(None)
            } else {
                Err(err)
            }
        }),
    };
    let text = |key: &str| -> PyResult<String> {
        Ok(get(key)?.and_then(|v| v.extract().ok()).unwrap_or_default())
    };
    let present = |key: &str| -> PyResult<bool> {
        Ok(get(key)?
            .map(|v| v.is_truthy())
            .transpose()?
            .unwrap_or(false))
    };
    Ok(Evidence {
        status: text("status")?,
        closed: text("reason_code")? == CLOSED,
        traded: present("orders")? || present("trades")?,
    })
}

#[pyfunction]
pub(super) fn normal_session_skip(result: &Bound<'_, PyAny>) -> PyResult<bool> {
    Ok(evidence(result)?.skipped())
}

#[pyfunction]
pub(super) fn session_closed_scope(result: &Bound<'_, PyAny>) -> PyResult<Option<&'static str>> {
    let Ok(row) = result.cast::<PyDict>() else {
        return Ok(None);
    };
    if row
        .get_item("task_status")?
        .is_some_and(|v| v.extract::<String>().ok().as_deref() == Some("TERMINATED"))
    {
        return Ok(None);
    }
    let head = evidence(result)?;
    if !head.closed {
        return Ok(None);
    }
    let Some(items) = row.get_item("symbol_results")? else {
        return Ok(head.scope(std::iter::empty()));
    };
    let Ok(symbols) = items.cast::<PyDict>() else {
        return Ok(None);
    };
    let mut facts = Vec::with_capacity(symbols.len());
    for (_, item) in symbols.iter() {
        if !item.is_instance_of::<PyDict>() {
            return Ok(None);
        }
        facts.push(evidence(&item)?);
    }
    Ok(head.scope(facts.into_iter().map(Some)))
}

#[derive(Clone, FromPyObject, IntoPyObject)]
#[pyo3(from_item_all)]
struct ReferenceQuote {
    price: f64,
    timestamp: i64,
}

#[pyclass(
    frozen,
    name = "StandardOutput",
    module = "axile.server._native._trading"
)]
pub(super) struct PyOutput {
    account_assets: Py<PyAssets>,
    inputs: Option<Py<PyInput>>,
    memory: Py<PyDict>,
    symbol_results: Py<PyDict>,
    status: Py<PyAny>,
    #[pyo3(get)]
    error: Option<String>,
    #[pyo3(get)]
    reason_code: Option<String>,
    outcome: Py<PyAny>,
    #[pyo3(get)]
    outcome_reason: Option<String>,
    #[pyo3(get)]
    execution_time: f64,
    #[pyo3(get)]
    channel_type: String,
    #[pyo3(get)]
    success: bool,
    #[pyo3(get)]
    replay_reference_quotes: Option<HashMap<String, ReferenceQuote>>,
    server_notification_context: Option<Py<PyDict>>,
    worker_error: Option<Py<PyDict>>,
}

const EMPTY_CLEAR: &str = "当前账户无持仓，无需清仓";

impl PyOutput {
    // 正式执行已有完整结论，不再从 Python 模型反查状态和成交。
    fn native(
        py: Python<'_>,
        state: &str,
        account_assets: Py<PyAssets>,
        channel_type: String,
        inputs: Option<Py<PyInput>>,
        execution_time: f64,
    ) -> PyResult<Self> {
        let model = py.import("axile.executor.models.execution_result")?;
        Ok(Self {
            account_assets,
            channel_type,
            inputs,
            execution_time,
            memory: PyDict::new(py).unbind(),
            symbol_results: PyDict::new(py).unbind(),
            status: model.getattr("ExecutionStatus")?.call1((state,))?.unbind(),
            outcome: model
                .getattr("ExecutionOutcome")?
                .call1((execution_outcome(state, false)?,))?
                .unbind(),
            success: conclusion::success(state),
            error: None,
            reason_code: None,
            outcome_reason: None,
            replay_reference_quotes: None,
            server_notification_context: None,
            worker_error: None,
        })
    }

    pub(super) fn closed(
        py: Python<'_>,
        (code, issue, rows): axile_accounting::resident::ClosedSession,
        input: Py<PyInput>,
        channel: String,
        elapsed: f64,
    ) -> PyResult<Self> {
        let state = if issue.is_some() { "BLOCKED" } else { "NOOP" };
        let mut out = Self::native(
            py,
            state,
            Py::new(py, PyAssets::unavailable(py)?)?,
            channel,
            Some(input),
            elapsed,
        )?;
        out.memory
            .bind(py)
            .set_item("message", conclusion::CLOSED_MESSAGE)?;
        out.reason_code = Some(code.into());
        out.error = issue.map(str::to_owned);
        out.outcome_reason = Some(issue.unwrap_or(conclusion::CLOSED_MESSAGE).into());
        let mut groups = HashMap::<String, Vec<PyOrder>>::new();
        for (row, execution) in rows {
            let orders = groups.entry(row.0 .0.clone()).or_default();
            let mut order = PyOrder::from(row);
            order.execution_id = execution;
            orders.push(order);
        }
        let model = py.import("axile.executor.models.execution_result")?;
        for (symbol, orders) in groups {
            let fields = PyDict::new(py);
            fields.set_item("symbol", &symbol)?;
            fields.set_item("orders", orders)?;
            fields.set_item(
                "status",
                model.getattr("ExecutionStatus")?.getattr("BLOCKED")?,
            )?;
            fields.set_item("reason_code", CLOSED)?;
            fields.set_item("error", "非交易时段，仍有未决委托")?;
            out.symbol_results.bind(py).set_item(
                symbol,
                model.getattr("AlgorithmResult")?.call((), Some(&fields))?,
            )?;
        }
        Ok(out)
    }

    pub(super) fn from_execution(
        summary: axile_accounting::engine::Summary,
        channel: String,
        elapsed: f64,
        strategies: &Bound<'_, PyDict>,
        references: &Bound<'_, PyDict>,
        assets: Py<PyAssets>,
        inputs: Option<Py<PyInput>>,
    ) -> PyResult<Self> {
        let py = strategies.py();
        let empty = summary.empty_clear && assets.get().empty();
        let assets = if summary.unavailable {
            Py::new(py, PyAssets::unavailable(py)?)?
        } else {
            assets
        };
        let mut out = Self::native(py, summary.status, assets, channel, inputs, elapsed)?;
        out.error = summary.error;
        out.reason_code = summary.reason_code;
        out.outcome_reason = summary.outcome_reason;
        if empty {
            out.memory.bind(py).set_item("message", EMPTY_CLEAR)?;
        }
        let model = py.import("axile.executor.models.execution_result")?;
        let results = out.symbol_results.bind(py);
        let mut quotes: HashMap<String, Py<PyPrice>> = references.extract()?;
        for (row, decision, sizing) in summary.rows {
            let (
                symbol,
                state,
                (start, target, final_volume, expected, confirmed),
                issue,
                orders,
                trades,
            ) = row;
            let fields = PyDict::new(py);
            fields.set_item("symbol", &symbol)?;
            fields.set_item("status", model.getattr("ExecutionStatus")?.call1((state,))?)?;
            fields.set_item("start_volume", start)?;
            fields.set_item("target_volume", target)?;
            fields.set_item("final_volume", final_volume)?;
            fields.set_item("expected_volume", expected)?;
            fields.set_item("position_confirmed", confirmed)?;
            fields.set_item("reason_code", issue.as_ref().map(|v| &v.0))?;
            fields.set_item("outcome_reason", issue.as_ref().map(|v| &v.1))?;
            fields.set_item(
                "orders",
                PyList::new(py, orders.into_iter().map(PyOrder::from))?,
            )?;
            fields.set_item(
                "trades",
                PyList::new(py, trades.into_iter().map(PyTrade::from))?,
            )?;
            fields.set_item("error", decision.error)?;
            fields.set_item("account_assets", &out.account_assets)?;
            if let Some(family) = decision.family {
                fields.set_item(
                    "reason_family",
                    model.getattr("ExecutionReasonFamily")?.call1((family,))?,
                )?;
            }
            let strategy = strategies.get_item(&symbol)?;
            if decision.confirmation && out.inputs.is_some() {
                fields.set_item("algorithm", "POSITION-CONFIRMATION")?;
            } else if let Some(s) = &strategy {
                fields.set_item("algorithm", s.getattr("name")?)?;
            } else if let Some(input) = &out.inputs {
                let config = input.get().get_symbol_algorithm(py, &symbol)?;
                let method = match config.bind(py).get_item("method")? {
                    Some(m) if m.is_truthy()? => Some(m),
                    _ => input.get().algorithm(py)?.bind(py).get_item("method")?,
                };
                if let Some(method) = method {
                    fields.set_item("algorithm", method.str()?)?;
                } else {
                    fields.set_item("algorithm", "SINGLE-MAKER")?;
                }
            }
            if let Some(s) = strategy {
                let tick = s.getattr("initial")?;
                if !quotes.is_empty()
                    && !tick.is_none()
                    && tick.extract::<Py<PyPrice>>()?.get().book_valid()
                {
                    quotes.remove(&symbol);
                }
                fields.set_item("first_tick", tick)?;
                fields.set_item("memory", s.getattr("memory")?)?;
                let rejected = s.getattr("rejection")?;
                if !rejected.is_none() {
                    fields.set_item("sizing", rejected)?;
                } else if let Some(size) = sizing.as_ref() {
                    let sizing = super::engine::sizing_model(py, &symbol, size)?;
                    let pricing = s.getattr("pricing")?;
                    if !pricing.is_none() {
                        pricing.call_method1("annotate", (&sizing,))?;
                    }
                    fields.set_item("sizing", sizing)?;
                }
            }
            results.set_item(
                symbol,
                model.getattr("AlgorithmResult")?.call((), Some(&fields))?,
            )?;
        }
        out.symbol_results = copy_fields(py, Some(results))?;
        // 回放只补没有有效首档的品种。
        for (symbol, quote) in quotes {
            let q = quote.get();
            let price = q.reference_price();
            if price != 0. {
                out.replay_reference_quotes
                    .get_or_insert_with(HashMap::new)
                    .insert(
                        symbol,
                        ReferenceQuote {
                            price,
                            timestamp: q.timestamp,
                        },
                    );
            }
        }
        Ok(out)
    }
}

impl PyOutput {
    fn select<'py>(&self, py: Python<'py>, name: &str) -> PyResult<Bound<'py, PyDict>> {
        let selected = PyDict::new(py);
        for (symbol, result) in self.symbol_results.bind(py).iter() {
            let value = result.getattr(name)?;
            if !value.is_none() {
                selected.set_item(symbol, value)?;
            }
        }
        Ok(selected)
    }
    fn filtered(
        &self,
        py: Python<'_>,
        predicate: impl Fn(&PyOrder) -> bool,
    ) -> PyResult<Vec<Py<PyOrder>>> {
        Ok(self
            .orders(py)?
            .into_iter()
            .filter(|o| predicate(o.get()))
            .collect())
    }
}

snapshot! { PyOutput {} [account_assets,memory,inputs,symbol_results,status,error,reason_code,outcome,outcome_reason,execution_time,channel_type,success,
    replay_reference_quotes, server_notification_context, worker_error]
    #[staticmethod]
    fn empty_clear(py: Python<'_>, assets: Py<PyAssets>, channel: String) -> PyResult<Self> {
        let output = Self::native(py, "NOOP", assets, channel, None, 0.)?;
        output.memory.bind(py).set_item("message", EMPTY_CLEAR)?;
        Ok(output)
    }

    #[new]
    #[allow(clippy::too_many_arguments)]
    #[pyo3(signature=(*,account_assets,status,channel_type,memory=None,inputs=None,symbol_results=None,error=None,reason_code=None,outcome=None,outcome_reason=None,execution_time=0.,success=true,
        replay_reference_quotes=None, server_notification_context=None, worker_error=None))]
    fn new(
        py: Python<'_>,
        account_assets: Py<PyAssets>,
        status: &Bound<'_, PyAny>,
        channel_type: String,
        memory: Option<&Bound<'_, PyDict>>,
        inputs: Option<Py<PyInput>>,
        symbol_results: Option<&Bound<'_, PyDict>>,
        mut error: Option<String>,
        mut reason_code: Option<String>,
        outcome: Option<&Bound<'_, PyAny>>,
        mut outcome_reason: Option<String>,
        execution_time: f64,
        success: bool,
        replay_reference_quotes: Option<HashMap<String, ReferenceQuote>>,
        server_notification_context: Option<&Bound<'_, PyDict>>,
        worker_error: Option<&Bound<'_, PyDict>>,
    ) -> PyResult<Self> {
        // 传输中的 success 只作展示，恢复时以实际状态为准。
        let _ = success;
        let model = py.import("axile.executor.models.execution_result")?;
        let status = model.getattr("ExecutionStatus")?.call1((status,))?;
        let state = status.extract::<String>()?;
        let success = conclusion::success(&state);
        let outcome = match outcome {
            Some(o) => model.getattr("ExecutionOutcome")?.call1((o,))?,
            None => model.getattr("ExecutionOutcome")?.call1((execution_outcome(&state,false)?,))?,
        };
        let symbol_results = copy_fields(py, symbol_results)?;
        let mut skipped = 0;
        let mut codes = std::collections::HashSet::<Option<String>>::new();
        let mut traded = false;
        for (_, result) in symbol_results.bind(py).iter() {
            let facts = evidence(&result)?;
            if success && facts.skipped() {skipped+=1;}
            if !success && !conclusion::success(&facts.status) {
                if error.is_none() {
                    error = result
                        .getattr("error")?
                        .extract::<Option<String>>()?
                        .filter(|s| !s.is_empty());
                }
                codes.insert(result.getattr("reason_code")?.extract()?);
                traded |= facts.traded;
            }
            if outcome_reason.is_none() && result.getattr("outcome")?.eq(&outcome)? {
                outcome_reason = result
                    .getattr("outcome_reason")?
                    .extract::<Option<String>>()?
                    .filter(|s| !s.is_empty());
            }
        }
        if let Some(message) = conclusion::skip_message(skipped) {
            outcome_reason = Some(message);
            reason_code.get_or_insert_with(||CLOSED.to_owned());
        } else if reason_code.is_none() && status.eq("BLOCKED")? && codes.len() == 1 {
            reason_code = codes
                .into_iter()
                .next()
                .flatten()
                .filter(|s| !s.is_empty() && !(traded && s == CLOSED));
        }
        Ok(Self {
            account_assets,
            inputs,
            memory: copy_fields(py, memory)?,
            symbol_results,
            status: status.unbind(),
            error,
            reason_code,
            outcome: outcome.unbind(),
            outcome_reason,
            execution_time,
            channel_type,
            success,
            replay_reference_quotes,
            server_notification_context: optional_fields(py, server_notification_context)?,
            worker_error: optional_fields(py, worker_error)?,
        })
    }
    #[getter]
    fn account_assets(&self, py: Python<'_>) -> Py<PyAssets> {
        self.account_assets.clone_ref(py)
    }
    #[getter]
    fn inputs(&self, py: Python<'_>) -> Option<Py<PyInput>> {
        self.inputs.as_ref().map(|i| i.clone_ref(py))
    }
    #[getter]
    fn status(&self, py: Python<'_>) -> Py<PyAny> {
        self.status.clone_ref(py)
    }
    #[getter]
    fn outcome(&self, py: Python<'_>) -> Py<PyAny> {
        self.outcome.clone_ref(py)
    }
    #[getter]
    fn memory(&self, py: Python<'_>) -> PyResult<Py<PyDict>> {
        copy_fields(py, Some(self.memory.bind(py)))
    }
    #[getter]
    fn symbol_results(&self, py: Python<'_>) -> PyResult<Py<PyDict>> {
        copy_fields(py, Some(self.symbol_results.bind(py)))
    }
    #[getter]
    fn worker_error(&self, py: Python<'_>) -> PyResult<Option<Py<PyDict>>> {
        optional_fields(py, self.worker_error.as_ref().map(|v| v.bind(py)))
    }
    #[getter]
    fn server_notification_context(&self, py: Python<'_>) -> PyResult<Option<Py<PyDict>>> {
        optional_fields(py, self.server_notification_context.as_ref().map(|v| v.bind(py)))
    }
    #[pyo3(signature=(*, replay_reference_quotes=None, server_notification_context=None))]
    fn with_context(&self, py: Python<'_>, replay_reference_quotes: Option<HashMap<String, ReferenceQuote>>,
        server_notification_context: Option<&Bound<'_, PyDict>>) -> PyResult<Self> {
        Ok(Self {
            account_assets: self.account_assets.clone_ref(py),
            inputs: self.inputs(py),
            memory: self.memory.clone_ref(py),
            symbol_results: self.symbol_results.clone_ref(py),
            status: self.status.clone_ref(py),
            error: self.error.clone(),
            reason_code: self.reason_code.clone(),
            outcome: self.outcome.clone_ref(py),
            outcome_reason: self.outcome_reason.clone(),
            execution_time: self.execution_time,
            channel_type: self.channel_type.clone(),
            success: self.success,
            replay_reference_quotes: replay_reference_quotes.or_else(|| self.replay_reference_quotes.clone()),
            server_notification_context: optional_fields(py, server_notification_context)?
                .or_else(|| self.server_notification_context.as_ref().map(|v| v.clone_ref(py))),
            worker_error: self.worker_error.as_ref().map(|v| v.clone_ref(py)),
        })
    }
    #[getter]
    fn orders(&self, py: Python<'_>) -> PyResult<Vec<Py<PyOrder>>> {
        let mut rows = Vec::new();
        for (_, r) in self.symbol_results.bind(py).iter() {
            rows.extend(r.getattr("orders")?.extract::<Vec<Py<PyOrder>>>()?);
        }
        Ok(rows)
    }
    #[getter]
    fn trades(&self, py: Python<'_>) -> PyResult<Vec<Py<PyTrade>>> {
        let mut rows = Vec::new();
        for (_, r) in self.symbol_results.bind(py).iter() {
            rows.extend(r.getattr("trades")?.extract::<Vec<Py<PyTrade>>>()?);
        }
        Ok(rows)
    }
    #[getter]
    fn target_volume<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        self.select(py, "target_volume")
    }
    #[getter]
    fn first_ticks<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        self.select(py, "first_tick")
    }
    fn get_total_orders(&self, py: Python<'_>) -> PyResult<usize> {
        Ok(self.orders(py)?.len())
    }
    fn get_filled_orders(&self, py: Python<'_>) -> PyResult<Vec<Py<PyOrder>>> {
        self.filtered(py, |o| axile_accounting::activity::terminal(&o.row.1 .4))
    }
    fn get_active_orders(&self, py: Python<'_>) -> PyResult<Vec<Py<PyOrder>>> {
        self.filtered(py, |o| axile_accounting::activity::active(&o.row.1 .4))
    }
    fn get_orders_by_symbol(&self, py: Python<'_>, symbol: &str) -> PyResult<Vec<Py<PyOrder>>> {
        self.filtered(py, |o| o.row.0 .0 == symbol)
    }
    fn get_symbols(&self, py: Python<'_>) -> PyResult<Vec<String>> {
        self.symbol_results.bind(py).keys().extract()
    }
    fn get_total_target_value(&self, py: Python<'_>) -> PyResult<f64> {
        let mut value = 0.;
        for (_, r) in self.symbol_results.bind(py).iter() {
            let tick = r.getattr("first_tick")?;
            if !tick.is_none() {
                if let Some(qty) = r.getattr("target_volume")?.extract::<Option<f64>>()? {
                    value += qty * tick.getattr("last_price")?.extract::<f64>()?;
                }
            }
        }
        Ok(value)
    }
    fn has_error(&self) -> bool {
        !self.success
    }
    fn get_error_message(&self, py: Python<'_>) -> PyResult<Option<String>> {
        if let Some(s) = self.error.as_ref().filter(|s| !s.is_empty()) {
            return Ok(Some(s.clone()));
        }
        Ok(self
            .memory
            .bind(py)
            .get_item("message")?
            .and_then(|m| m.extract().ok()))
    }
}

// 仅用于新写入。历史记录读取保留原始结论与缺省字段。
#[pyfunction]
pub(super) fn record_conclusion(
    row: &Bound<'_, PyDict>,
    succeeded: bool,
    terminated: bool,
    message: &str,
) -> PyResult<bool> {
    let scope = if succeeded || terminated {
        None
    } else {
        session_closed_scope(row.as_any())?
    };
    let task = conclusion::task_status(terminated, succeeded, scope);
    if task != "FAILED" || !row.contains("task_status")? {
        row.set_item("task_status", task)?;
    }
    if terminated {
        row.set_item("outcome", "terminated")?;
    } else {
        if !succeeded {
            for (key, value) in [
                ("status", "FAILED"),
                ("error", message),
                ("outcome_reason", message),
            ] {
                if !row.contains(key)? {
                    row.set_item(key, value)?;
                }
            }
            if scope.is_some()
                && !row
                    .get_item("outcome_reason")?
                    .map(|v| v.is_truthy())
                    .transpose()?
                    .unwrap_or(false)
            {
                let issue = row
                    .get_item("error")?
                    .and_then(|v| v.extract::<String>().ok())
                    .filter(|s| !s.is_empty());
                row.set_item("outcome_reason", issue.as_deref().unwrap_or(message))?;
            }
        }
        if let Some(status) = row
            .get_item("status")?
            .and_then(|v| v.extract::<String>().ok())
        {
            if let Some(outcome) = conclusion::outcome_from_status(&status) {
                row.set_item("outcome", outcome)?;
            }
        }
    }
    Ok(scope.is_some())
}
