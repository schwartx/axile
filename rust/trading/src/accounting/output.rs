//! 账户执行结论取自同一批品种结果，保留委托、成交和首笔行情的原生快照。
use super::{
    assets::PyAssets,
    copy_fields,
    facts::{snapshot, PyOrder, PyTrade},
    optional_fields,
    request::PyInput,
};
use pyo3::{prelude::*, types::PyDict};
use std::collections::HashMap;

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
        let session = py.import("axile.executor.session_closed")?;
        let closed: String = session.getattr("COMMON_SESSION_CLOSED")?.extract()?;
        let status = model.getattr("ExecutionStatus")?.call1((status,))?;
        let ok = model.getattr("is_success_status")?;
        let success = ok.call1((&status,))?.is_truthy()?;
        let outcome = match outcome {
            Some(o) => model.getattr("ExecutionOutcome")?.call1((o,))?,
            None => model.call_method1("outcome_from_status", (&status,))?,
        };
        let symbol_results = copy_fields(py, symbol_results)?;
        let mut skipped = 0;
        let mut codes = std::collections::HashSet::<Option<String>>::new();
        let mut traded = false;
        for (_, result) in symbol_results.bind(py).iter() {
            if success
                && session
                    .call_method1("normal_session_skip", (&result,))?
                    .is_truthy()?
            {
                skipped += 1;
            }
            if !success && !ok.call1((result.getattr("status")?,))?.is_truthy()? {
                if error.is_none() {
                    error = result
                        .getattr("error")?
                        .extract::<Option<String>>()?
                        .filter(|s| !s.is_empty());
                }
                codes.insert(result.getattr("reason_code")?.extract()?);
                traded |= result.getattr("orders")?.is_truthy()?
                    || result.getattr("trades")?.is_truthy()?;
            }
            if outcome_reason.is_none() && result.getattr("outcome")?.eq(&outcome)? {
                outcome_reason = result
                    .getattr("outcome_reason")?
                    .extract::<Option<String>>()?
                    .filter(|s| !s.is_empty());
            }
        }
        if skipped > 0 {
            outcome_reason = Some(format!("{skipped} 个品种休市，已跳过"));
            reason_code.get_or_insert(closed);
        } else if reason_code.is_none() && status.eq("BLOCKED")? && codes.len() == 1 {
            reason_code = codes
                .into_iter()
                .next()
                .flatten()
                .filter(|s| !s.is_empty() && !(traded && *s == closed));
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
