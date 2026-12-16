//! Python 只持有账户级账本。各渠道独立提供账户观测和行情。
mod ledger;
use pyo3::prelude::*;

pub fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<ledger::PyFills>()?;
    m.add_class::<ledger::PyTurnover>()?;
    m.add_class::<ledger::PyReview>()?;
    m.add_class::<ledger::PyAudit>()?;
    m.add_class::<ledger::PyScope>()?;
    m.add_class::<ledger::PyLedger>()
}
