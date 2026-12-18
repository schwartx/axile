//! 账本行的不可变 Python 视图。查询结果拥有该时点的数据，不能借用随后会更新的实体。
use axile_accounting::activity::{self, CtpKey, OrderRow, TradeRow};
use axile_accounting::assets::Conversion;
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyTuple, PyType};

// Python 属性直接读取所持有的账本行，算法不再按下标拆装一遍。
macro_rules! view {
    ($class:ident {
        $($name:ident : $ty:ty = ($i:tt $(, $j:tt)*),)*
    } $($methods:tt)*) => {
        #[pymethods]
        impl $class {
            $(
                #[getter]
                fn $name(&self) -> &$ty {
                    &self.row.$i $(.$j)*
                }
            )*
            $($methods)*
        }
    };
}
pub(super) use view;

// 可跨进程的快照用同一张映射定义属性和传输字段。
macro_rules! snapshot {
    ($class:ident {
        $($name:ident : $ty:ty = ($($index:tt),+),)*
    } [$($other:ident),*] $($methods:tt)*) => {
        super::facts::view! { $class {
            $($name: $ty = ($($index),+),)*
        }
            #[classattr]
            fn __snapshot_fields__(py: Python<'_>) -> PyResult<Py<pyo3::types::PyTuple>> {
                Ok(pyo3::types::PyTuple::new(py, [$(stringify!($name),)* $(stringify!($other)),*])?.unbind())
            }
            fn __copy__(slf: Py<Self>) -> Py<Self> { slf }
            fn __deepcopy__(slf: Py<Self>, _memo: &Bound<'_, PyDict>) -> Py<Self> { slf }
            fn __reduce__(slf: &Bound<'_, Self>) -> PyResult<Py<PyAny>> {
                Ok(slf.py().import("axile.common.serialization")?
                    .call_method1("_snapshot_reduce", (slf,))?.unbind())
            }
            $($methods)*
        }
    };
}
pub(super) use snapshot;

pub(super) fn observed(py: Python<'_>, time: Option<String>) -> PyResult<String> {
    match time {
        Some(t) => Ok(t),
        None => py
            .import("axile.executor.ledger_codec")?
            .call_method0("observed_at")?
            .extract(),
    }
}

fn enumeration<'py>(py: Python<'py>, name: &str, value: &str) -> PyResult<Bound<'py, PyAny>> {
    py.import("axile.executor.constants.trading")?
        .getattr(name)?
        .call1((value,))
}

fn conversion(py: Python<'_>, value: Option<&Bound<'_, PyAny>>) -> PyResult<Option<Conversion>> {
    value
        .map(|v| {
            py.import("axile.executor.ledger_codec")?
                .call_method1("conversion", (v,))?
                .extract()
        })
        .transpose()
}

fn evidence(py: Python<'_>, value: &Option<Conversion>) -> PyResult<Option<Py<PyAny>>> {
    value
        .as_ref()
        .map(|s| {
            Ok(py
                .import("axile.executor.ledger_codec")?
                .call_method1("decode_conversion", (s,))?
                .unbind())
        })
        .transpose()
}

#[pyclass(frozen, name = "Order", module = "axile.server._native._trading")]
pub(super) struct PyOrder {
    pub row: OrderRow,
    #[pyo3(get)]
    pub execution_id: Option<String>,
}

impl From<OrderRow> for PyOrder {
    fn from(row: OrderRow) -> Self {
        Self {
            row,
            execution_id: None,
        }
    }
}

impl PyOrder {
    fn snapshot(&self) -> Self {
        Self {
            row: self.row.clone(),
            execution_id: self.execution_id.clone(),
        }
    }
}

// 同一组字段同时定义 Python 查询视图和原生持久化证据。
macro_rules! fact {
    ($class:ident {
        $($name:ident : $ty:ty = ($($index:tt),+),)*
    } $($rest:tt)*) => {
        snapshot! { $class { $($name: $ty = ($($index),+),)* } $($rest)* }
        impl $class {
            fn fields(&self) -> serde_json::Value {
                serde_json::json!({$(stringify!($name): self.$name(),)*})
            }
        }
    };
}

fn conversion_fields(value: &Conversion) -> serde_json::Value {
    use serde_json::json;
    let index = |v: &axile_accounting::assets::Index| {
        json!({
            "symbol":v.0,"index":v.1,"ask_rate":v.2,"time_ms":v.3,
            "received_at":v.4,"source":v.5,"valuation_type":v.6,"assumed_at":v.7
        })
    };
    let reference = value.3.as_ref().map_or_else(
        || json!({}),
        |(quote, base, generation)| {
            json!({
                "quote_index":index(quote),"base_index":index(base),"generation":generation
            })
        },
    );
    json!({"price_currency":value.0,"value_currency":value.1,"rate":value.2,"reference":reference})
}

impl PyOrder {
    pub(super) fn record(&self) -> serde_json::Value {
        use serde_json::json;
        let mut row = self.fields();
        row["direction"] = json!(self.row.1 .0);
        row["order_type"] = json!(self.row.1 .1);
        row["execution_id"] = json!(self.execution_id);
        row["value_conversion"] = json!(self.row.2.conversion.as_ref().map(conversion_fields));
        row["raw"] = json!(self.raw());
        row["remaining_volume"] = json!(self.remaining_volume());
        row["filled_ratio"] = json!(self.filled_ratio());
        row
    }
}

impl PyTrade {
    pub(super) fn record(&self) -> serde_json::Value {
        use serde_json::json;
        let mut row = self.fields();
        row["value_conversion"] = json!(self.row.2.conversion.as_ref().map(conversion_fields));
        row["raw"] = json!(self.raw());
        row
    }
}

fact! { PyOrder {
    symbol: str = (0,0),
    account_id: Option<String> = (2,account_id),
    order_id: str = (0,1),
    volume: f64 = (1,2),
    price: f64 = (1,3),
    status: str = (1,4),
    filled_volume: f64 = (1,5),
    avg_price: f64 = (1,6),
    create_time: str = (1,7),
    update_time: str = (1,8),
    native_symbol: str = (2,native_symbol),
    exchange_order_id: str = (2,exchange_order_id),
    trading_day: str = (2,trading_day),
    exchange_id: str = (2,exchange_id),
    offset: str = (2,offset),
    ctp_key: Option<CtpKey> = (2,ctp_key),
    avg_from_trades: bool = (2,avg_from_trades),
    exchange_time: Option<String> = (2,exchange_time),
    client_order_id: str = (2,client_order_id),
    position_side: str = (2,position_side),
    last_msg: str = (2,last_msg),
} [direction, order_type, execution_id, value_conversion, raw]
    #[classattr]
    const BUY: &'static str = activity::BUY;
    #[classattr]
    const SELL: &'static str = activity::SELL;
    #[classattr]
    const LIMIT: &'static str = activity::LIMIT_ORDER;
    #[classattr]
    const MARKET: &'static str = activity::MARKET_ORDER;

    #[new]
    #[allow(clippy::too_many_arguments)]
    #[pyo3(signature = (order_id, symbol, direction, order_type, volume, price=0., *,
        status=activity::SUBMITTED, filled_volume=0., avg_price=0., create_time=None, update_time=None,
        trading_day="", exchange_id="", offset="", position_side="", client_order_id="",
        account_id=None, native_symbol="", exchange_order_id="", raw="", exchange_time=None,
        execution_id=None, ctp_key=None, avg_from_trades=false, last_msg="", value_conversion=None))]
    fn new(
        py: Python<'_>,
        order_id: String,
        symbol: String,
        direction: String,
        order_type: String,
        volume: f64,
        price: f64,
        status: &str,
        filled_volume: f64,
        avg_price: f64,
        create_time: Option<String>,
        update_time: Option<String>,
        trading_day: &str,
        exchange_id: &str,
        offset: &str,
        position_side: &str,
        client_order_id: &str,
        account_id: Option<String>,
        native_symbol: &str,
        exchange_order_id: &str,
        raw: &str,
        exchange_time: Option<String>,
        execution_id: Option<String>,
        ctp_key: Option<CtpKey>,
        avg_from_trades: bool,
        last_msg: &str,
        value_conversion: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Self> {
        if !matches!(direction.as_str(), Self::BUY | Self::SELL)
            || !matches!(order_type.as_str(), Self::LIMIT | Self::MARKET)
        {
            return Err(pyo3::exceptions::PyValueError::new_err(
                "委托方向或类型无效",
            ));
        }
        let fields = (
            direction,
            order_type,
            volume,
            price,
            status.into(),
            filled_volume,
            avg_price,
            observed(py, create_time)?,
            observed(py, update_time)?,
        );
        let info = activity::OrderInfo {
            account_id,
            exchange_time,
            conversion: conversion(py, value_conversion)?,
            native_symbol: native_symbol.into(),
            exchange_order_id: exchange_order_id.into(),
            trading_day: trading_day.into(),
            exchange_id: exchange_id.into(),
            offset: offset.into(),
            ctp_key,
            avg_from_trades,
            client_order_id: client_order_id.into(),
            position_side: position_side.into(),
            last_msg: last_msg.into(),
        };
        Ok(Self {
            row: ((symbol, order_id), fields, info, raw.into()),
            execution_id,
        })
    }

    #[classmethod]
    #[pyo3(signature = (*args, **kwargs))]
    fn create<'py>(
        cls: &Bound<'py, PyType>,
        args: &Bound<'py, PyTuple>,
        kwargs: Option<&Bound<'py, PyDict>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        cls.call(args, kwargs)
    }
    // 仅比较入账事实。
    fn __eq__(&self, other: &Self) -> bool {
        self.row.0 == other.row.0 && self.row.1 == other.row.1 && self.row.2 == other.row.2
    }
    fn with_conversion(&self, py: Python<'_>, value: &Bound<'_, PyAny>) -> PyResult<Self> {
        let mut next = self.snapshot();
        next.row.2.conversion = conversion(py, Some(value))?;
        Ok(next)
    }
    #[getter]
    fn direction<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        enumeration(py, "OrderDirection", &self.row.1 .0)
    }
    #[getter]
    fn order_type<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        enumeration(py, "OrderType", &self.row.1 .1)
    }
    #[getter]
    fn raw(&self) -> &str {
        self.row.3.for_display()
    }
    #[getter]
    fn value_conversion(&self, py: Python<'_>) -> PyResult<Option<Py<PyAny>>> {
        evidence(py, &self.row.2.conversion)
    }
    #[getter]
    fn remaining_volume(&self) -> f64 {
        (self.row.1 .2 - self.row.1 .5).max(0.)
    }
    #[getter]
    fn filled_ratio(&self) -> f64 {
        if self.row.1 .2 > 0. {
            self.row.1 .5 / self.row.1 .2
        } else {
            0.
        }
    }
    #[classattr]
    fn __json_properties__() -> (&'static str, &'static str) {
        ("remaining_volume", "filled_ratio")
    }
    fn is_completed(&self) -> bool {
        activity::terminal(&self.row.1 .4)
    }
    fn is_active(&self) -> bool {
        activity::active(&self.row.1 .4)
    }
    fn to_dict(slf: &Bound<'_, Self>) -> PyResult<Py<PyAny>> {
        Ok(slf
            .py()
            .import("axile.common.serialization")?
            .call_method1("to_payload", (slf,))?
            .unbind())
    }
    fn __repr__(&self) -> String {
        let ((symbol, id), (direction, _, volume, price, status, ..), ..) = &self.row;
        format!("Order(id={id}, symbol={symbol}, {direction} {volume} @ {price}, status={status})")
    }
}

#[pyclass(frozen, name = "Trade", module = "axile.server._native._trading")]
pub(super) struct PyTrade {
    pub row: TradeRow,
}

impl From<TradeRow> for PyTrade {
    fn from(row: TradeRow) -> Self {
        Self { row }
    }
}

fact! { PyTrade {
    symbol: str = (0,0),
    account_id: Option<String> = (2,account_id),
    trading_day: str = (0,1),
    exchange_id: str = (0,2),
    trade_id: str = (0,3),
    order_id: str = (1,0),
    trade_time: str = (1,1),
    trade_volume: f64 = (1,2),
    trade_price: f64 = (1,3),
    trade_value: f64 = (1,4),
    native_symbol: str = (2,native_symbol),
    exchange_order_id: str = (2,exchange_order_id),
    direction: str = (2,direction),
    offset: str = (2,offset),
    position_side: str = (2,position_side),
    timestamp: Option<i64> = (2,timestamp),
    client_order_id: str = (2,client_order_id),
    commission: Option<f64> = (2,commission),
    commission_asset: str = (2,commission_asset),
    hedge_flag: str = (2,hedge_flag),
    order_sys_id: str = (2,order_sys_id),
    offset_flag: str = (2,offset_flag),
} [value_conversion, raw]
    #[new]
    #[allow(clippy::too_many_arguments)]
    #[pyo3(signature = (trade_id, symbol="", order_id="", trade_time=None, trade_volume=0., trade_price=0.,
        direction="", offset="", trading_day="", exchange_id="", position_side="", timestamp=None, hedge_flag="",
        offset_flag="", order_sys_id="", account_id=None, native_symbol="", exchange_order_id="", client_order_id="",
        commission=None, commission_asset="", *, trade_value=None, raw="", value_conversion=None))]
    fn new(
        py: Python<'_>,
        trade_id: String,
        symbol: &str,
        order_id: &str,
        trade_time: Option<String>,
        trade_volume: f64,
        trade_price: f64,
        direction: &str,
        offset: &str,
        trading_day: &str,
        exchange_id: &str,
        position_side: &str,
        timestamp: Option<i64>,
        hedge_flag: &str,
        offset_flag: &str,
        order_sys_id: &str,
        account_id: Option<String>,
        native_symbol: &str,
        exchange_order_id: &str,
        client_order_id: &str,
        commission: Option<f64>,
        commission_asset: &str,
        trade_value: Option<f64>,
        raw: &str,
        value_conversion: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Self> {
        let key = (
            symbol.into(),
            trading_day.into(),
            exchange_id.into(),
            trade_id,
        );
        let fill = (
            order_id.into(),
            observed(py, trade_time)?,
            trade_volume,
            trade_price,
            trade_value.unwrap_or(trade_volume * trade_price),
        );
        let info = activity::TradeInfo {
            account_id,
            conversion: conversion(py, value_conversion)?,
            native_symbol: native_symbol.into(),
            exchange_order_id: exchange_order_id.into(),
            direction: direction.into(),
            offset: offset.into(),
            position_side: position_side.into(),
            timestamp,
            client_order_id: client_order_id.into(),
            commission,
            commission_asset: commission_asset.into(),
            hedge_flag: hedge_flag.into(),
            order_sys_id: order_sys_id.into(),
            offset_flag: offset_flag.into(),
        };
        Ok(Self {
            row: (key, fill, info, raw.into()),
        })
    }

    #[classmethod]
    #[pyo3(signature = (*args, **kwargs))]
    fn create<'py>(
        cls: &Bound<'py, PyType>,
        args: &Bound<'py, PyTuple>,
        kwargs: Option<&Bound<'py, PyDict>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        cls.call(args, kwargs)
    }
    // 仅比较入账事实。
    fn __eq__(&self, other: &Self) -> bool {
        self.row.0 == other.row.0 && self.row.1 == other.row.1 && self.row.2 == other.row.2
    }
    #[getter]
    fn raw(&self) -> &str {
        self.row.3.for_display()
    }
    #[getter]
    fn value_conversion(&self, py: Python<'_>) -> PyResult<Option<Py<PyAny>>> {
        evidence(py, &self.row.2.conversion)
    }
    fn __repr__(&self) -> String {
        let ((symbol, _, _, id), (order, _, qty, price, _), ..) = &self.row;
        format!("Trade(id={id}, symbol={symbol}, order_id={order}, volume={qty}, price={price})")
    }
}

#[pyclass(frozen, name = "OrderStatus", module = "axile.server._native._trading")]
pub(super) struct PyOrderStatus;

#[pymethods]
impl PyOrderStatus {
    #[classattr]
    const PENDING: &'static str = activity::PENDING;
    #[classattr]
    const SUBMITTED: &'static str = activity::SUBMITTED;
    #[classattr]
    const PARTIALLY_FILLED: &'static str = activity::PARTIALLY_FILLED;
    #[classattr]
    const FILLED: &'static str = activity::FILLED;
    #[classattr]
    const CANCELED: &'static str = activity::CANCELED;
    #[classattr]
    const REJECTED: &'static str = activity::REJECTED;
    #[classattr]
    const EXPIRED: &'static str = activity::EXPIRED;
    #[classattr]
    const UNKNOWN: &'static str = activity::UNKNOWN;

    #[classattr]
    #[pyo3(name = "ACTIVE_STATUSES")]
    fn active_statuses(py: Python<'_>) -> PyResult<Py<PyTuple>> {
        Ok(PyTuple::new(py, activity::ACTIVE_STATUSES.iter().copied())?.unbind())
    }
    #[classattr]
    #[pyo3(name = "COMPLETED_STATUSES")]
    fn completed_statuses(py: Python<'_>) -> PyResult<Py<PyTuple>> {
        Ok(PyTuple::new(py, activity::TERMINAL_STATUSES.iter().copied())?.unbind())
    }
    #[staticmethod]
    fn is_active(status: &str) -> bool {
        activity::active(status)
    }
    #[staticmethod]
    fn is_completed(status: &str) -> bool {
        activity::terminal(status)
    }
}
