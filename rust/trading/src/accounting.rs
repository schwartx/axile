//! Python 只持有账户级账本。各渠道独立提供账户观测和行情。
mod engine;
mod ledger;
use pyo3::prelude::*;

pub fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add(
        "TERMINAL_STATUSES",
        axile_accounting::activity::TERMINAL_STATUSES.to_vec(),
    )?;
    m.add(
        "LedgerCommandError",
        m.py().get_type::<ledger::LedgerCommandError>(),
    )?;
    m.add_class::<ledger::PyTurnover>()?;
    m.add_class::<ledger::PyReview>()?;
    m.add_class::<ledger::PyAudit>()?;
    m.add_class::<engine::PyCommand>()?;
    m.add_class::<ledger::PublicRequests>()?;
    m.add_class::<ledger::PyLedger>()
}
