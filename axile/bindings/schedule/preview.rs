use axile_accounting::china_stock::{is_auction, SPECIAL};
use axile_core::runtime::schedule::preview::{hhmm, validate_phase};
use pyo3::types::PyDict;
use pyo3::{exceptions::PyValueError, prelude::*};

#[pyfunction]
fn validate_stock_phase(name: &str, time: &str, enabled: bool) -> PyResult<()> {
    validate_phase(name, time, enabled).map_err(PyValueError::new_err)
}

pub(crate) fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    let starts = PyDict::new(m.py());
    let mut auctions = Vec::new();
    for (name, start, _) in SPECIAL {
        starts.set_item(name, hhmm(start))?;
        if is_auction(name) {
            auctions.push(name);
        }
    }
    m.add("STOCK_PHASE_STARTS", starts)?;
    m.add("AUCTION_PHASES", auctions)?;
    m.add_function(wrap_pyfunction!(validate_stock_phase, m)?)
}
