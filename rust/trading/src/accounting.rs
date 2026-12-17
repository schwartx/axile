//! Python 只持有账户级账本。各渠道独立提供账户观测和行情。
mod assets;
mod engine;
mod facts;
mod gm;
mod ledger;
mod output;
mod price;
mod replay;
mod request;
use pyo3::prelude::*;
use pyo3::types::PyDict;

pub fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add(
        "COMMON_SESSION_CLOSED",
        axile_accounting::conclusion::CLOSED,
    )?;
    m.add(
        "SESSION_CLOSED_MESSAGE",
        axile_accounting::conclusion::CLOSED_MESSAGE,
    )?;
    m.add_function(wrap_pyfunction!(output::session_closed_scope, m)?)?;
    m.add_function(wrap_pyfunction!(output::normal_session_skip, m)?)?;
    m.add_function(wrap_pyfunction!(output::execution_outcome, m)?)?;
    m.add_function(wrap_pyfunction!(output::record_conclusion, m)?)?;
    m.add_function(wrap_pyfunction!(output::is_success_status, m)?)?;
    m.add_class::<replay::Capture>()?;
    m.add_class::<price::PyPrice>()?;
    m.add_class::<price::PyFeed>()?;
    m.add_function(wrap_pyfunction!(request::position_targets, m)?)?;
    m.add_function(wrap_pyfunction!(request::matches_symbol_control, m)?)?;
    m.add_class::<request::PyInput>()?;
    m.add_class::<gm::GMSymbolResolver>()?;
    m.add_class::<output::PyOutput>()?;
    m.add_class::<facts::PyOrder>()?;
    m.add_class::<facts::PyTrade>()?;
    m.add_class::<assets::PyFee>()?;
    m.add_class::<assets::PyPosition>()?;
    m.add_class::<assets::PyAssets>()?;
    m.add_class::<facts::PyOrderStatus>()?;
    m.add(
        "DEGRADED_SOURCES",
        pyo3::types::PyTuple::new(
            m.py(),
            axile_accounting::assets::DEGRADED_SOURCES.iter().copied(),
        )?,
    )?;
    m.add(
        "LedgerCommandError",
        m.py().get_type::<ledger::LedgerCommandError>(),
    )?;
    m.add_class::<ledger::PyTurnover>()?;
    m.add_class::<engine::ReportRow>()?;
    m.add_class::<engine::PyCommand>()?;
    m.add_class::<engine::PyOrderState>()?;
    m.add_class::<engine::PyQuantities>()?;
    m.add_class::<engine::PyProgress>()?;
    m.add_class::<ledger::PublicRequests>()?;
    m.add_class::<ledger::PyLedger>()
}

fn copy_fields(py: Python<'_>, fields: Option<&Bound<'_, PyDict>>) -> PyResult<Py<PyDict>> {
    let Some(fields) = fields else {
        return Ok(PyDict::new(py).unbind());
    };
    if fields.iter().all(|(_, v)| {
        v.is_none()
            || v.is_exact_instance_of::<pyo3::types::PyString>()
            || v.is_exact_instance_of::<pyo3::types::PyFloat>()
            || v.is_exact_instance_of::<pyo3::types::PyInt>()
            || v.is_exact_instance_of::<pyo3::types::PyBool>()
    }) {
        return Ok(fields.copy()?.unbind());
    }
    py.import("copy")?
        .call_method1("deepcopy", (fields,))?
        .extract()
        .map_err(Into::into)
}

// 嵌套插件与审计数据在快照边界隔离。未提供的字段不创建空字典。
fn optional_fields(
    py: Python<'_>,
    fields: Option<&Bound<'_, PyDict>>,
) -> PyResult<Option<Py<PyDict>>> {
    fields
        .map(|fields| copy_fields(py, Some(fields)))
        .transpose()
}
