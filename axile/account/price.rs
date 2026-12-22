//! 盘口与来源时间属于同一次观测。交易接口更正时间、补齐字段时保留原快照。
pub(super) mod validation;
#[cfg(feature = "python")]
use super::ledger::facts::snapshot;
use axile_storage::number_value;
#[cfg(feature = "python")]
use pyo3::{
    exceptions::{PyIndexError, PyValueError},
    prelude::*,
    types::PyDict,
};
use serde_json::{json, Value};
use std::sync::Arc;

pub(crate) use PriceData as PyPrice;
type Levels = Vec<(f64, f64)>;

fn valid_side(side: &Levels, descending: bool) -> bool {
    side.first().is_some_and(|(_, q)| *q > 0.)
        && side
            .iter()
            .all(|(p, q)| p.is_finite() && q.is_finite() && *p > 0. && *q >= 0.)
        && side.windows(2).all(|pair| {
            if descending {
                pair[0].0 > pair[1].0
            } else {
                pair[0].0 < pair[1].0
            }
        })
}

fn valid(bids: &Levels, asks: &Levels) -> bool {
    valid_side(bids, true) && valid_side(asks, false) && bids[0].0 <= asks[0].0
}

// 信号跟随使用的标记价与可选资金费。行情不保留任何 SDK 对象。
type MarkEvent = (i64, f64, Option<f64>);

#[derive(Clone, PartialEq, Default)]
#[cfg_attr(
    feature = "python",
    pyclass(
        frozen,
        from_py_object,
        name = "PriceData",
        module = "axile.shared._native._trading"
    )
)]
pub(crate) struct PriceData {
    pub(crate) row: Arc<(String, f64, Levels, Levels, f64, f64)>,
    pub(crate) timestamp: i64,
    pub(crate) update_time: String,
    pub(crate) volume_known: bool,
    pub(crate) volume_is_cumulative: bool,
    pub(crate) source: String,
    pub(crate) time_basis: String,
    pub(crate) native_symbol: String,
    pub(crate) exchange_id: String,
    pub(crate) trading_day: String,
    pub(crate) received_at: f64,
    pub(crate) lower_limit_price: f64,
    pub(crate) upper_limit_price: f64,
    pub(crate) pre_settlement_price: Option<f64>,
    pub(crate) volume_multiple: Option<f64>,
    pub(crate) price_tick: Option<f64>,
    pub(crate) valuation_reference: bool,
    pub(crate) valuation_source: Option<String>,
    pub(crate) event_date: String,
    pub(crate) event_clock: String,
    pub(crate) event_millisec: i64,
    pub(crate) event_time_source: String,
    pub(crate) event_time_status: String,
    pub(crate) event_time_reason: String,
    pub(crate) raw_trading_day: String,
    pub(crate) normalized_date: String,
    pub(crate) price_basis: String,
    pub(crate) last_trade_price: Option<f64>,
    pub(crate) mark_price: Option<f64>,
    pub(crate) quote_to_base_rate: Option<f64>,
    pub(crate) follow_events: Option<Vec<MarkEvent>>,
    pub(crate) sim_time_us: Option<i64>,
    pub(crate) sim_seq: Option<i64>,
    pub(crate) valid_until_us: Option<i64>,
    pub(crate) field_quality: Option<std::collections::HashMap<String, String>>,
    pub(crate) error: Option<String>,
}

// Python 快照和内部 JSON 共用字段顺序，非有限价格保留原值。
macro_rules! price_snapshot {
    ($($name:ident $(: $kind:ident)?),*; $($methods:tt)*) => {
        impl PyPrice {
            pub(super) fn payload(&self) -> Value {
                let (symbol, last, bids, asks, volume, turnover) = self.row.as_ref();
                let levels = |side: &Levels| Value::Array(side.iter().map(|&(p, q)| {
                    Value::Array(vec![number_value(p), number_value(q)])
                }).collect());
                let mut value = json!({"symbol": symbol});
                value["last_price"] = number_value(*last);
                value["bids"] = levels(bids);
                value["asks"] = levels(asks);
                value["volume"] = number_value(*volume);
                value["turnover"] = number_value(*turnover);
                $(value[stringify!($name)] = price_snapshot!(@value self.$name $(, $kind)?);)*
                value
            }
        }
#[cfg(feature="python")]
        snapshot! { PyPrice {
            symbol: str = (0),
            last_price: f64 = (1),
            bids: Levels = (2),
            asks: Levels = (3),
            volume: f64 = (4),
            turnover: f64 = (5),
        } [$($name),*] |_price, _py| {}
            $(
                #[getter]
                fn $name(&self,py:Python<'_>)->PyResult<Py<PyAny>>{pyo3::IntoPyObjectExt::into_py_any(&self.$name,py)}
            )*
            $($methods)* }
    };
    (@value $v:expr, number) => { number_value($v) };
    (@value $v:expr, optional) => { $v.map_or(Value::Null, number_value) };
    (@value $v:expr, events) => {
        $v.as_ref().map_or(Value::Null, |rows| Value::Array(rows.iter().map(|&(t, p, rate)| {
            Value::Array(vec![t.into(), number_value(p), rate.map_or(Value::Null, number_value)])
        }).collect()))
    };
    (@value $v:expr) => { json!($v) };
}

price_snapshot! {
    timestamp, update_time, volume_known, volume_is_cumulative,
    source, time_basis, native_symbol, exchange_id,
    trading_day, received_at: number, lower_limit_price: number, upper_limit_price: number,
    pre_settlement_price: optional, volume_multiple: optional, price_tick: optional, valuation_reference,
    valuation_source, event_date, event_clock, event_millisec,
    event_time_source, event_time_status, event_time_reason, raw_trading_day,
    normalized_date, price_basis, last_trade_price: optional, mark_price: optional,
    quote_to_base_rate: optional, follow_events: events, sim_time_us, sim_seq,
    valid_until_us, field_quality, error;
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
        error=None))]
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
        follow_events: Option<Vec<MarkEvent>>,
        sim_time_us: Option<i64>,
        sim_seq: Option<i64>,
        valid_until_us: Option<i64>,
        field_quality: Option<std::collections::HashMap<String, String>>,
        error: Option<String>,
    ) -> Self {
        Self {
            row: Arc::new((symbol, last_price, bids, asks, volume, turnover)),
            timestamp,
            update_time,
            volume_known,
            volume_is_cumulative,
            source: source.into(),
            time_basis: time_basis.into(),
            native_symbol: native_symbol.into(),
            exchange_id: exchange_id.into(),
            trading_day: trading_day.into(),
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
        }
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
        Self {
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
            ..self.clone()
        }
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

impl PriceData {
    pub(super) fn known_volume(&self) -> Option<f64> {
        self.volume_known.then_some(self.row.4)
    }
    pub(super) fn stock_reference_price(&self) -> f64 {
        let minute = (self.timestamp.div_euclid(60_000) + 8 * 60).rem_euclid(1440) as u16;
        axile_accounting::china_stock::reference_price(
            minute,
            self.row.1,
            self.row.2.first().map(|x| x.0),
            self.row.3.first().map(|x| x.0),
        )
    }
    pub(super) fn reference_price(&self) -> f64 {
        if self.timestamp > 0 && self.row.1.is_finite() && self.row.1 > 0. {
            self.row.1
        } else {
            0.
        }
    }
    pub(super) fn book_valid(&self) -> bool {
        valid(&self.row.2, &self.row.3)
    }
}
