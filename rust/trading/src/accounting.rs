//! Python 只持有账户级账本。各渠道独立提供账户观测和行情。
mod assets;
mod engine;
mod facts;
mod ledger;
mod output;
mod price;
mod request;
use pyo3::prelude::*;
use pyo3::types::PyDict;

pub fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<price::PyPrice>()?;
    m.add_class::<request::PyInput>()?;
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
    m.add_class::<ledger::PyReview>()?;
    m.add_class::<ledger::PyAudit>()?;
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
}

fn updated_extra(
    py: Python<'_>,
    old: &Py<PyDict>,
    fields: Option<&Bound<'_, PyDict>>,
) -> PyResult<Py<PyDict>> {
    let extra = old.bind(py).copy()?;
    if let Some(fields) = fields {
        for (key, value) in copy_fields(py, Some(fields))?.bind(py).iter() {
            extra.set_item(key, value)?;
        }
    }
    Ok(extra.unbind())
}
