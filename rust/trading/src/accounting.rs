//! Python 只持有账户级账本。各渠道独立提供账户观测和行情。
mod assets;
mod engine;
mod facts;
mod ledger;
use pyo3::prelude::*;

pub fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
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
