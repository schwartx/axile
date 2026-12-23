//! 实盘与仿真共用的交易绑定，以及内存撮合和跟随结算。
#[path = "shared/trading/account.rs"]
mod account;
#[path = "shared/trading/exchange.rs"]
mod exchange;
#[cfg(feature = "runtime")]
pub use axile_core::pb;
#[cfg(feature = "python")]
use axile_core::{broker_registry, instrument};
#[cfg(feature = "python")]
#[path = "bindings/mod.rs"]
mod bindings;
#[cfg(feature = "python")]
#[path = "bindings/futures_close.rs"]
mod futures_close;
#[cfg(feature = "python")]
#[path = "brokers/gm/symbols.rs"]
mod gm;
#[cfg(feature = "python")]
#[path = "shared/trading/input.rs"]
mod input;
#[path = "shared/trading/market.rs"]
mod market;
#[cfg(feature = "python")]
#[path = "brokers/tq/symbols.rs"]
mod tq;
#[cfg(feature = "runtime")]
use axile_core::runtime;
#[cfg(feature = "python")]
#[path = "main/supervisor/mod.rs"]
mod supervisor;
pub use account::{settle_follow, Request, Summary};
#[cfg(all(feature = "runtime", not(feature = "python")))]
pub use axile_accounting::engine::{Failure, Notice, PositionView, QuoteRequest};
pub use exchange::{Exchange, Fill, Order};
pub use market::{Quote, Side, SCALE};
#[cfg(all(feature = "runtime", not(feature = "python")))]
pub use runtime::execution::driver::{Algorithms, Leg, Run};
#[cfg(all(feature = "runtime", not(feature = "python")))]
pub use runtime::{
    clock::Clock as AccountClock, start_account, validate_connection, Error as AccountError,
    Running, Strategy,
};

#[cfg(feature = "python")]
mod python {
    use axile_accounting::calendar;
    use chrono::{NaiveDate, NaiveDateTime};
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

    // 两组接口必须共享 SQLite 实例、连接池和提交监听器。
    #[pymodule]
    fn _core(m: &Bound<'_, PyModule>) -> PyResult<()> {
        axile_storage::python::register(m)?;
        m.add_class::<crate::bindings::instrument::Instrument>()?;
        m.add_function(pyo3::wrap_pyfunction!(
            crate::bindings::instrument::catalog_products,
            m
        )?)?;
        m.add_function(wrap_pyfunction!(crate::tq::tq_to_axile, m)?)?;
        m.add_function(wrap_pyfunction!(crate::gm::to_gm, m)?)?;
        m.add_function(wrap_pyfunction!(crate::gm::gm_to_axile, m)?)?;
        m.add_function(wrap_pyfunction!(crate::gm::gm_tick_size, m)?)?;
        crate::supervisor::register(m)?;
        crate::bindings::api::register(m)?;
        m.add_wrapped(pyo3::wrap_pymodule!(_trading))
    }

    #[pyfunction]
    fn is_trading_day(day: NaiveDate) -> Option<bool> {
        calendar::is_trading_day(day)
    }

    #[pyfunction]
    fn trading_day(local: NaiveDateTime) -> PyResult<NaiveDate> {
        calendar::trading_day(local)
            .ok_or_else(|| PyValueError::new_err("交易日历不可用，无法确认交易日"))
    }

    #[pyfunction]
    fn previous_trading_day(day: NaiveDate) -> Option<NaiveDate> {
        calendar::previous_trading_day(day)
    }

    #[pyfunction]
    fn night_session(start: NaiveDate) -> (NaiveDate, Option<bool>) {
        calendar::night_session(start)
    }

    #[pyfunction]
    fn session_contains(
        start: chrono::NaiveTime,
        end: chrono::NaiveTime,
        clock: chrono::NaiveTime,
    ) -> bool {
        use chrono::Timelike;
        let minute = |t: chrono::NaiveTime| (t.num_seconds_from_midnight() / 60) as u16;
        axile_accounting::engine::session_end(minute(start), minute(end), minute(clock)).is_some()
    }

    #[pyfunction]
    fn stock_phase(minute: u16) -> &'static str {
        axile_accounting::china_stock::phase(minute)
    }

    #[pyfunction]
    fn stock_can_cancel(phase: &str) -> bool {
        axile_accounting::china_stock::can_cancel(phase)
    }

    #[pymodule]
    fn _trading(m: &Bound<'_, PyModule>) -> PyResult<()> {
        crate::bindings::api::register_trading(m)?;
        crate::futures_close::register(m)?;
        m.add("CHINA_COVERAGE_START", calendar::START)?;
        m.add("CHINA_COVERAGE_END", calendar::END)?;
        m.add_function(wrap_pyfunction!(is_trading_day, m)?)?;
        m.add_function(wrap_pyfunction!(trading_day, m)?)?;
        m.add_function(wrap_pyfunction!(previous_trading_day, m)?)?;
        m.add_function(wrap_pyfunction!(night_session, m)?)?;
        use axile_accounting::china_stock;
        m.add("STOCK_REGULAR", china_stock::REGULAR)?;
        m.add(
            "STOCK_SPECIAL",
            china_stock::SPECIAL
                .map(|(name, start, end)| (name, start, end, china_stock::is_auction(name))),
        )?;
        m.add_function(wrap_pyfunction!(session_contains, m)?)?;
        m.add_function(wrap_pyfunction!(stock_phase, m)?)?;
        m.add_function(wrap_pyfunction!(stock_can_cancel, m)?)?;
        m.add_function(wrap_pyfunction!(settle_follow, m)?)?;
        m.add_function(wrap_pyfunction!(mark_contracts, m)?)
    }
}

#[cfg(feature = "python")]
fn notification_hash(code: &str) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(code.trim().as_bytes()))
}
