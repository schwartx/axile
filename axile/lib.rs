//! 实盘与仿真共用的交易绑定，以及内存撮合和跟随结算。
#[path = "shared/trading/account.rs"]
mod account;
#[path = "shared/trading/exchange.rs"]
mod exchange;
#[cfg(feature = "runtime")]
#[path = "shared/trading/futures_close.rs"]
mod futures_close;
#[cfg(feature = "python")]
#[path = "brokers/gm/symbols.rs"]
mod gm;
#[cfg(feature = "python")]
#[path = "shared/trading/input.rs"]
mod input;
#[cfg(feature = "python")]
#[path = "shared/protocol/instrument.rs"]
mod instrument;
#[path = "shared/trading/market.rs"]
mod market;
#[cfg(feature = "runtime")]
#[path = "shared/trading/product_index.rs"]
mod product_index;
#[cfg(feature = "python")]
#[path = "brokers/tq/symbols.rs"]
mod tq;
#[cfg(feature = "runtime")]
#[allow(dead_code)]
pub(crate) mod pb {
    include!(concat!(env!("OUT_DIR"), "/axile.account.v1.rs"));
}
#[cfg(feature = "python")]
#[path = "main/supervisor/mod.rs"]
mod supervisor;
#[cfg(feature = "python")]
#[path = "account/mod.rs"]
mod runtime;
pub use account::{settle_follow, Request, Summary};
pub use exchange::{Exchange, Fill, Order};
pub use market::{Quote, Side, SCALE};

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

    type TraceEvents = Vec<(String, Option<String>)>;
    #[pyfunction]
    fn trace_drain(
        py: Python<'_>,
        dir: std::path::PathBuf,
        pos: u64,
    ) -> PyResult<(u64, Vec<u8>, TraceEvents)> {
        py.detach(move || {
            let mut reader = axile_trace::Reader::open(dir.join("events.ring"))?;
            reader.resume(pos)?;
            let mut data = axile_trace::MAGIC.to_vec();
            let mut events = vec![];
            if reader.drain(&mut data)? != 0 {
                let map = std::fs::read_to_string(dir.join("map.tsv"))?;
                axile_trace::visit(&data, &map, |site, text| {
                    events.push((site.to_owned(), text.map(str::to_owned)));
                    Ok(())
                })?;
            }
            Ok((reader.position(), data, events))
        })
    }

    // 两组接口必须共享 SQLite 实例、连接池和提交监听器。
    #[pymodule]
    fn _core(m: &Bound<'_, PyModule>) -> PyResult<()> {
        axile_storage::python::register(m)?;
        m.add_class::<crate::pb::Instrument>()?;
        m.add_function(pyo3::wrap_pyfunction!(crate::instrument::catalog_products,m)?)?;
        m.add_function(wrap_pyfunction!(crate::tq::tq_to_axile, m)?)?;
        m.add_function(wrap_pyfunction!(crate::gm::to_gm, m)?)?;
        m.add_function(wrap_pyfunction!(crate::gm::gm_to_axile, m)?)?;
        m.add_function(wrap_pyfunction!(crate::gm::gm_tick_size, m)?)?;
        crate::supervisor::register(m)?;
        crate::runtime::api::register(m)?;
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
    fn session_contains(start: chrono::NaiveTime, end: chrono::NaiveTime, clock: chrono::NaiveTime) -> bool {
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
        m.add_function(wrap_pyfunction!(trace_drain, m)?)?;
        crate::runtime::api::register_trading(m)?;
        crate::futures_close::register(m)?;
        m.add("CHINA_COVERAGE_START", calendar::START)?;
        m.add("CHINA_COVERAGE_END", calendar::END)?;
        m.add_function(wrap_pyfunction!(is_trading_day, m)?)?;
        m.add_function(wrap_pyfunction!(trading_day, m)?)?;
        m.add_function(wrap_pyfunction!(previous_trading_day, m)?)?;
        m.add_function(wrap_pyfunction!(night_session, m)?)?;
        use axile_accounting::china_stock;
        m.add("STOCK_REGULAR", china_stock::REGULAR)?;
        m.add("STOCK_SPECIAL", china_stock::SPECIAL.map(|(name, start, end)| {
            (name, start, end, china_stock::is_auction(name))
        }))?;
        m.add_function(wrap_pyfunction!(session_contains, m)?)?;
        m.add_function(wrap_pyfunction!(stock_phase, m)?)?;
        m.add_function(wrap_pyfunction!(stock_can_cancel, m)?)?;
        m.add_function(wrap_pyfunction!(settle_follow, m)?)?;
        m.add_function(wrap_pyfunction!(mark_contracts, m)?)
    }
}
