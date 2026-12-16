//! 纯内存模拟。调用方提供时钟、行情和初始状态。
mod account;
#[cfg(feature = "python")]
mod accounting;
mod exchange;
#[cfg(feature = "python")]
mod input;
mod market;
#[cfg(feature = "python")]
mod product_index;
pub use account::{settle_follow, Request, Summary};
pub use exchange::{Exchange, Fill, Order};
pub use market::{Quote, Side, SCALE};

#[cfg(feature = "python")]
mod python {
    use pyo3::types::{PyDict, PyDictMethods};
    use pyo3::{exceptions::PyValueError, prelude::*, IntoPyObjectExt};
    use serde::de::DeserializeOwned;

    fn decode<T: DeserializeOwned>(data: Bound<'_, PyDict>) -> PyResult<T> {
        T::deserialize(crate::input::Input(data.into_any()))
            .map_err(|e| PyValueError::new_err(format!("合约模拟输入无效：{e}")))
    }

    #[pyclass]
    struct ContractSession(Option<crate::Request>);

    #[pymethods]
    impl ContractSession {
        fn settle(
            &mut self,
            py: Python<'_>,
            targets: Bound<'_, PyDict>,
            additions: Bound<'_, PyDict>,
        ) -> PyResult<Py<PyAny>> {
            let targets = decode(targets)?;
            let additions = decode(additions)?;
            let request = self
                .0
                .take()
                .ok_or_else(|| PyValueError::new_err("本轮信号已结算"))?;
            let result = py
                .detach(|| request.settle(targets, additions))
                .map_err(PyValueError::new_err)?;
            (&result).into_py_any(py)
        }
    }

    #[pyfunction]
    fn mark_contracts(
        py: Python<'_>,
        state: Bound<'_, PyDict>,
        contracts: Bound<'_, PyDict>,
        hedge: bool,
    ) -> PyResult<(Py<PyAny>, ContractSession)> {
        let input = crate::Request::opening(decode(state)?, decode(contracts)?, hedge);
        let (summary, contracts) = py
            .detach(|| input.evaluate())
            .map_err(PyValueError::new_err)?;
        let view = (&summary).into_py_any(py)?;
        Ok((
            view,
            ContractSession(Some(summary.resume(contracts, hedge))),
        ))
    }

    #[pyfunction]
    fn settle_follow(
        py: Python<'_>,
        equity: f64,
        cash: f64,
        fee_bps: f64,
        previous: &Bound<'_, PyDict>,
        targets: &Bound<'_, PyDict>,
        prices: &Bound<'_, PyDict>,
    ) -> PyResult<crate::account::Settlement> {
        let mut rows = Vec::with_capacity(prices.len());
        for (symbol, price) in prices.iter() {
            let quantity = |positions: &Bound<'_, PyDict>| match positions.get_item(&symbol)? {
                Some(q) => q.extract::<f64>(),
                None => Ok(0.),
            };
            rows.push((quantity(previous)?, quantity(targets)?, price.extract()?));
        }
        py.detach(|| crate::settle_follow(equity, cash, fee_bps, rows))
            .map_err(PyValueError::new_err)
    }

    #[pyfunction]
    fn futures_close_priority(product: &str) -> Option<&'static str> {
        let priorities = include_bytes!(concat!(env!("OUT_DIR"), "/priorities.bin"));
        match priorities[crate::product_index::product_index(product)?] {
            b'Y' => Some("yesterday_first"),
            b'T' => Some("today_first"),
            _ => None,
        }
    }

    #[pymodule]
    fn _simulation(m: &Bound<'_, PyModule>) -> PyResult<()> {
        crate::accounting::register(m)?;
        m.add_function(wrap_pyfunction!(futures_close_priority, m)?)?;
        m.add(
            "FUTURES_PRESETS",
            pyo3::types::PyBytes::new(
                m.py(),
                include_bytes!(concat!(env!("OUT_DIR"), "/presets.json")),
            ),
        )?;
        m.add(
            "FUTURES_PRESETS_ZSTD",
            pyo3::types::PyBytes::new(
                m.py(),
                include_bytes!(concat!(env!("OUT_DIR"), "/presets.json.zst")),
            ),
        )?;
        m.add_function(wrap_pyfunction!(settle_follow, m)?)?;
        m.add_function(wrap_pyfunction!(mark_contracts, m)?)
    }
}
