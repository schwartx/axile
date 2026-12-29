use super::ledger::facts::snapshot;
use axile_core::runtime::price::{valid, Levels, MarkEvent, PriceData as Quote};
use std::sync::Arc;
pub mod validation;
#[derive(Clone, PartialEq)]
#[pyclass(frozen, from_py_object, module = "axile.shared._native._trading")]
// 自定义结算事件只走隔离行情进程到模拟柜台的 JSON 通道。
pub struct PriceData(pub Quote, Option<serde_json::Value>);
impl From<Quote> for PriceData {
    fn from(row: Quote) -> Self {
        Self(row, None)
    }
}
impl std::ops::Deref for PriceData {
    type Target = Quote;
    fn deref(&self) -> &Quote {
        &self.0
    }
}
use pyo3::{
    exceptions::{PyIndexError, PyValueError},
    prelude::*,
    types::PyDict,
};
fn custom_history<'py>(
    trading_day: &str,
    follow_events: Option<&Bound<'py, PyAny>>,
    extra: Option<&Bound<'py, PyDict>>,
) -> PyResult<(String, Option<Vec<MarkEvent>>, Option<serde_json::Value>)> {
    let mut day = trading_day.to_string();
    let mut history = follow_events.cloned();
    if let Some(extra) = extra {
        for (key, value) in extra.iter() {
            match key.extract::<String>()?.as_str() {
                "trading_day" if day.is_empty() => day = value.extract()?,
                "follow_events" if history.is_none() => history = Some(value),
                name => {
                    return Err(PyValueError::new_err(format!(
                        "重复或不支持的行情字段 {name}"
                    )))
                }
            }
        }
    }
    let (follow_events, structured) = match history {
        Some(value) if !value.is_none() => match value.extract::<Vec<MarkEvent>>() {
            Ok(rows) => (Some(rows), None),
            Err(_) => {
                let rows = super::codec::payload(&value)?;
                if !rows
                    .as_array()
                    .is_some_and(|a| a.iter().all(|e| e.is_object()))
                {
                    return Err(PyValueError::new_err(
                        "行情事件应为三元组列表或事件对象列表",
                    ));
                }
                (None, Some(rows))
            }
        },
        _ => (None, None),
    };
    Ok((day, follow_events, structured))
}
macro_rules! price_snapshot {
    (follow_events: events, $($name:ident $(: $kind:ident)?),*; $($methods:tt)*) => {
        snapshot! { PriceData {
            symbol: str = (0),
            last_price: f64 = (1),
            bids: Levels = (2),
            asks: Levels = (3),
            volume: f64 = (4),
            turnover: f64 = (5),
        } [$($name),*] |price, py| {follow_events:price.follow_events(py)?,}
            #[getter]
            fn follow_events(&self,py:Python<'_>)->PyResult<Py<PyAny>> {
                if let Some(events)=&self.1 {
                    return axile_storage::python::json_to_py(py,events);
                }
                pyo3::IntoPyObjectExt::into_py_any(&self.0.follow_events,py)
            }
            $(
                #[getter]
                fn $name(&self,py:Python<'_>)->PyResult<Py<PyAny>>{pyo3::IntoPyObjectExt::into_py_any(&self.$name,py)}
            )*
            $($methods)* }
    };
}

axile_core::price_fields! { price_snapshot
    #[new]
    #[allow(clippy::too_many_arguments)]
    #[pyo3(signature=(*, symbol, last_price, bids, asks, volume, timestamp, update_time, turnover=0.,
        volume_known=true, volume_is_cumulative=false, source="", time_basis="",
        native_symbol="", exchange_id="", trading_day="", received_at=0.,
        lower_limit_price=0., upper_limit_price=0., pre_settlement_price=None, volume_multiple=None,
        price_tick=None, valuation_reference=false, valuation_source=None, event_date="",
        event_clock="", event_millisec=0, event_time_source="", event_time_status="",
        event_time_reason="", raw_trading_day="", normalized_date="", price_basis="",
        last_trade_price=None, mark_price=None, quote_to_base_rate=None, follow_events=None,
        sim_time_us=None, sim_seq=None, valid_until_us=None, field_quality=None,
        error=None, extra=None))]
    fn new(
        symbol: String,
        last_price: f64,
        bids: Levels,
        asks: Levels,
        volume: f64,
        timestamp: i64,
        update_time: String,
        turnover: f64,
        volume_known: bool,
        volume_is_cumulative: bool,
        source: &str,
        time_basis: &str,
        native_symbol: &str,
        exchange_id: &str,
        trading_day: &str,
        received_at: f64,
        lower_limit_price: f64,
        upper_limit_price: f64,
        pre_settlement_price: Option<f64>,
        volume_multiple: Option<f64>,
        price_tick: Option<f64>,
        valuation_reference: bool,
        valuation_source: Option<String>,
        event_date: &str,
        event_clock: &str,
        event_millisec: i64,
        event_time_source: &str,
        event_time_status: &str,
        event_time_reason: &str,
        raw_trading_day: &str,
        normalized_date: &str,
        price_basis: &str,
        last_trade_price: Option<f64>,
        mark_price: Option<f64>,
        quote_to_base_rate: Option<f64>,
        follow_events: Option<&Bound<'_,PyAny>>,
        sim_time_us: Option<i64>,
        sim_seq: Option<i64>,
        valid_until_us: Option<i64>,
        field_quality: Option<std::collections::HashMap<String, String>>,
        error: Option<String>,
        extra: Option<&Bound<'_,PyDict>>,
    ) -> PyResult<Self> {
        let (day, follow_events, structured) = custom_history(trading_day, follow_events, extra)?;
        Ok(Self(Quote {
            row: Arc::new((symbol, last_price, bids, asks, volume, turnover)),
            timestamp,
            update_time,
            volume_known,
            volume_is_cumulative,
            source: source.into(),
            time_basis: time_basis.into(),
            native_symbol: native_symbol.into(),
            exchange_id: exchange_id.into(),
            trading_day: day,
            received_at,
            lower_limit_price,
            upper_limit_price,
            pre_settlement_price,
            volume_multiple,
            price_tick,
            valuation_reference,
            valuation_source,
            event_date: event_date.into(),
            event_clock: event_clock.into(),
            event_millisec,
            event_time_source: event_time_source.into(),
            event_time_status: event_time_status.into(),
            event_time_reason: event_time_reason.into(),
            raw_trading_day: raw_trading_day.into(),
            normalized_date: normalized_date.into(),
            price_basis: price_basis.into(),
            last_trade_price,
            mark_price,
            quote_to_base_rate,
            follow_events,
            sim_time_us,
            sim_seq,
            valid_until_us,
            field_quality,
            error,
        },structured))
    }

    #[allow(clippy::too_many_arguments)]
    #[pyo3(signature=(*,
        timestamp=None, update_time=None, volume_known=None, source=None,
        time_basis=None, exchange_id=None, trading_day=None, received_at=None,
        lower_limit_price=None, upper_limit_price=None, pre_settlement_price=None, volume_multiple=None,
        price_tick=None, valuation_reference=None, valuation_source=None, event_time_status=None,
        event_time_reason=None, raw_trading_day=None, normalized_date=None))]
    fn updated(
        &self,
        timestamp: Option<i64>,
        update_time: Option<String>,
        volume_known: Option<bool>,
        source: Option<String>,
        time_basis: Option<String>,
        exchange_id: Option<String>,
        trading_day: Option<String>,
        received_at: Option<f64>,
        lower_limit_price: Option<f64>,
        upper_limit_price: Option<f64>,
        pre_settlement_price: Option<f64>,
        volume_multiple: Option<f64>,
        price_tick: Option<f64>,
        valuation_reference: Option<bool>,
        valuation_source: Option<String>,
        event_time_status: Option<String>,
        event_time_reason: Option<String>,
        raw_trading_day: Option<String>,
        normalized_date: Option<String>,
    ) -> Self {
        Self(Quote {
            timestamp: timestamp.unwrap_or(self.timestamp),
            update_time: update_time.unwrap_or_else(|| self.update_time.clone()),
            volume_known: volume_known.unwrap_or(self.volume_known),
            source: source.unwrap_or_else(|| self.source.clone()),
            time_basis: time_basis.unwrap_or_else(|| self.time_basis.clone()),
            exchange_id: exchange_id.unwrap_or_else(|| self.exchange_id.clone()),
            trading_day: trading_day.unwrap_or_else(|| self.trading_day.clone()),
            received_at: received_at.unwrap_or(self.received_at),
            lower_limit_price: lower_limit_price.unwrap_or(self.lower_limit_price),
            upper_limit_price: upper_limit_price.unwrap_or(self.upper_limit_price),
            pre_settlement_price: pre_settlement_price.or(self.pre_settlement_price),
            volume_multiple: volume_multiple.or(self.volume_multiple),
            price_tick: price_tick.or(self.price_tick),
            valuation_reference: valuation_reference.unwrap_or(self.valuation_reference),
            valuation_source: valuation_source.or_else(|| self.valuation_source.clone()),
            event_time_status: event_time_status.unwrap_or_else(|| self.event_time_status.clone()),
            event_time_reason: event_time_reason.unwrap_or_else(|| self.event_time_reason.clone()),
            raw_trading_day: raw_trading_day.unwrap_or_else(|| self.raw_trading_day.clone()),
            normalized_date: normalized_date.unwrap_or_else(|| self.normalized_date.clone()),
            ..self.0.clone()
        },self.1.clone())
    }

    #[staticmethod]
    fn valid_book(bids: Levels, asks: Levels) -> bool {valid(&bids,&asks)}
    #[getter]
    fn get_known_volume(&self)->Option<f64>{self.known_volume()}
    #[getter]
    fn get_reference_price(&self)->f64{self.reference_price()}
    #[getter]
    fn get_stock_reference_price(&self)->f64{self.stock_reference_price()}
    #[getter]
    fn get_book_valid(&self)->bool{self.book_valid()}
    #[getter]
    fn best_bid(&self) -> PyResult<f64> {
        self.row.2
            .first()
            .map(|v| v.0)
            .ok_or_else(|| PyIndexError::new_err("list index out of range"))
    }
    #[getter]
    fn best_ask(&self) -> PyResult<f64> {
        self.row.3
            .first()
            .map(|v| v.0)
            .ok_or_else(|| PyIndexError::new_err("list index out of range"))
    }
    fn get_spread(&self) -> Option<f64> {
        Some(self.row.3.first()?.0 - self.row.2.first()?.0)
    }
    fn get_mid_price(&self) -> Option<f64> {
        Some(self.row.2.first()?.0 / 2. + self.row.3.first()?.0 / 2.)
    }
    fn is_valid(&self) -> bool {
        self.book_valid() && self.reference_price()>0.
    }
    #[getter]
    fn timestamp_datetime<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, pyo3::types::PyDateTime>> {
        pyo3::types::PyDateTime::from_timestamp(py, self.timestamp as f64 / 1000., None)
    }
    fn to_dict<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> { self._snapshot(py) }
    fn validate(&self) -> PyResult<()> {
        if self
            .row
            .2
            .iter()
            .chain(&self.row.3)
            .any(|(p, q)| !p.is_finite() || !q.is_finite())
        {
            return Err(PyValueError::new_err("盘口价格和数量必须是有限数值"));
        }
        Ok(())
    }
    fn __eq__(&self, other: &Self) -> bool {
        self == other
    }
    fn __repr__(&self) -> String {
        format!(
            "PriceData(symbol={}, last_price={}, timestamp={})",
            self.row.0, self.row.1, self.timestamp
        )
    }
}
