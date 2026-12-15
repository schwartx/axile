//! 纯内存模拟。调用方提供时钟、行情和初始状态。
mod account;
#[cfg(feature = "python")]
mod accounting;
mod exchange;
#[cfg(feature = "python")]
mod input;
mod market;
pub use account::{settle_follow, Request, Summary};
pub use exchange::{Exchange, Fill, Order};
pub use market::{Quote, Side, SCALE};

#[cfg(feature = "python")]
mod python {
    use pyo3::{exceptions::PyValueError, prelude::*};
    use serde::Deserialize;

    #[pyfunction]
    fn simulate_contracts(
        py: Python<'_>,
        request: Bound<'_, pyo3::types::PyDict>,
    ) -> PyResult<crate::Summary> {
        let input = crate::Request::deserialize(crate::input::Input(request.into_any()))
            .map_err(|e| PyValueError::new_err(format!("合约模拟输入无效：{e}")))?;
        py.detach(|| input.run()).map_err(PyValueError::new_err)
    }
    #[pyfunction]
    fn settle_follow(
        equity: f64,
        cash: f64,
        fee_bps: f64,
        rows: Vec<crate::account::Row>,
    ) -> PyResult<crate::account::Settlement> {
        crate::settle_follow(equity, cash, fee_bps, rows).map_err(PyValueError::new_err)
    }
    #[pymodule]
    fn _simulation(m: &Bound<'_, PyModule>) -> PyResult<()> {
        crate::accounting::register(m)?;
        m.add_function(wrap_pyfunction!(settle_follow, m)?)?;
        m.add_function(wrap_pyfunction!(simulate_contracts, m)?)
    }
}
