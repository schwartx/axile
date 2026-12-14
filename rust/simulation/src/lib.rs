//! 纯内存模拟。调用方提供时钟、行情和初始状态。
mod account;
mod exchange;
mod market;
pub use account::{settle_follow, Request};
pub use exchange::{Exchange, Fill, Order};
pub use market::{Quote, Side, SCALE};

#[cfg(feature = "python")]
mod python {
    use pyo3::{exceptions::PyValueError, prelude::*};
    #[pyfunction]
    fn simulate_contracts(py: Python<'_>, request: &str) -> PyResult<String> {
        let input: crate::Request = serde_json::from_str(request)
            .map_err(|e| PyValueError::new_err(format!("合约模拟输入无效：{e}")))?;
        py.detach(|| input.run().map(|result| result.to_string()))
            .map_err(PyValueError::new_err)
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
        m.add_function(wrap_pyfunction!(settle_follow, m)?)?;
        m.add_function(wrap_pyfunction!(simulate_contracts, m)?)
    }
}
