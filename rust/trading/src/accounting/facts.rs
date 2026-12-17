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
    py.import("axile.executor.models.unified_order")?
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

// 柜台回调可以带有私有上下文；只有经白名单筛选的 raw 进入历史账本。
#[derive(Default)]
struct Channel {
    account_id: Option<String>,
    native_symbol: String,
    exchange_order_id: String,
    extra: Option<Py<PyDict>>,
}

impl Channel {
    fn clone_ref(&self, py: Python<'_>) -> Self {
        Self {
            account_id: self.account_id.clone(),
            native_symbol: self.native_symbol.clone(),
            exchange_order_id: self.exchange_order_id.clone(),
            extra: self.extra.as_ref().map(|d| d.clone_ref(py)),
        }
    }
    #[allow(clippy::too_many_arguments)]
    fn capture(
        py: Python<'_>,
        kind: &str,
        raw: String,
        account_id: Option<String>,
        native_symbol: String,
        exchange_order_id: String,
        extra: Option<&Bound<'_, PyDict>>,
        attributes: Option<&Bound<'_, PyDict>>,
    ) -> PyResult<(Self, String)> {
        let (extra, raw) = if extra.is_none()
            && attributes.is_none()
            && native_symbol.is_empty()
            && exchange_order_id.is_empty()
        {
            (None, raw)
        } else {
            py.import("axile.executor.ledger_codec")?
                .call_method1(
                    "channel_fields",
                    (
                        kind,
                        raw,
                        &native_symbol,
                        &exchange_order_id,
                        extra,
                        attributes,
                    ),
                )?
                .extract()?
        };
        Ok((
            Self {
                account_id,
                native_symbol,
                exchange_order_id,
                extra,
            },
            raw,
        ))
    }

    fn fields(&self, py: Python<'_>) -> PyResult<Py<PyDict>> {
        match &self.extra {
            Some(d) => py.import("copy")?.call_method1("deepcopy", (d,))?.extract(),
            None => Ok(PyDict::new(py).unbind()),
        }
    }
}

#[pyclass(frozen, name = "Order", module = "axile.server._native._trading")]
pub(super) struct PyOrder {
    pub row: OrderRow,
    channel: Channel,
    #[pyo3(get)]
    exchange_time: Option<String>,
    #[pyo3(get)]
    pub execution_id: Option<String>,
}

impl From<OrderRow> for PyOrder {
    fn from(row: OrderRow) -> Self {
        Self {
            row,
            channel: Channel::default(),
            exchange_time: None,
            execution_id: None,
        }
    }
}

impl PyOrder {
    fn snapshot(&self, py: Python<'_>) -> Self {
        Self {
            row: self.row.clone(),
            channel: self.channel.clone_ref(py),
            exchange_time: self.exchange_time.clone(),
            execution_id: self.execution_id.clone(),
        }
    }
}

snapshot! { PyOrder {
    symbol: str = (0,0),
    order_id: str = (0,1),
    volume: f64 = (1,2),
    price: f64 = (1,3),
    status: str = (1,4),
    filled_volume: f64 = (1,5),
    avg_price: f64 = (1,6),
    create_time: str = (1,7),
    update_time: str = (1,8),
    raw: str = (2,0),
    trading_day: str = (2,2),
    exchange_id: str = (2,3),
    offset: str = (2,4),
    ctp_key: Option<CtpKey> = (2,5),
    avg_from_trades: bool = (2,6),
    client_order_id: str = (2,7),
    position_side: str = (2,8),
    last_msg: str = (2,9),
} [direction, order_type, account_id, native_symbol, exchange_order_id, exchange_time, execution_id, value_conversion, extra]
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
        execution_id=None, ctp_key=None, avg_from_trades=false, last_msg="", value_conversion=None,
        extra=None, **attributes))]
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
        extra: Option<&Bound<'_, PyDict>>,
        attributes: Option<&Bound<'_, PyDict>>,
    ) -> PyResult<Self> {
        if !matches!(direction.as_str(), Self::BUY | Self::SELL)
            || !matches!(order_type.as_str(), Self::LIMIT | Self::MARKET)
        {
            return Err(pyo3::exceptions::PyValueError::new_err(
                "委托方向或类型无效",
            ));
        }
        let (channel, raw) = Channel::capture(
            py,
            "order",
            raw.into(),
            account_id,
            native_symbol.into(),
            exchange_order_id.into(),
            extra,
            attributes,
        )?;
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
        let info = (
            raw,
            conversion(py, value_conversion)?,
            trading_day.into(),
            exchange_id.into(),
            offset.into(),
            ctp_key,
            avg_from_trades,
            client_order_id.into(),
            position_side.into(),
            last_msg.into(),
        );
        Ok(Self {
            row: ((symbol, order_id), fields, info),
            channel,
            exchange_time,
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
        let fields = match kwargs {
            Some(d) => d.clone(),
            None => PyDict::new(cls.py()),
        };
        if !fields.contains("channel_type")? {
            fields.set_item("channel_type", "unknown")?;
        }
        if !fields.contains("raw_order_data")? {
            fields.set_item("raw_order_data", PyDict::new(cls.py()))?;
        }
        cls.call(args, Some(&fields))
    }
    // 比较入账事实，渠道私有的回调上下文不随历史快照下发。
    fn __eq__(&self, other: &Self) -> bool {
        self.row == other.row && self.channel.account_id == other.channel.account_id
    }
    fn with_order_id(&self, py: Python<'_>, order_id: String) -> Self {
        let mut next = self.snapshot(py);
        next.row.0 .1 = order_id;
        next
    }
    fn with_conversion(&self, py: Python<'_>, value: &Bound<'_, PyAny>) -> PyResult<Self> {
        let mut next = self.snapshot(py);
        next.row.2 .1 = conversion(py, Some(value))?;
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
    fn account_id(&self) -> Option<&str> {
        self.channel.account_id.as_deref()
    }
    #[getter]
    fn native_symbol(&self) -> &str {
        &self.channel.native_symbol
    }
    #[getter]
    fn exchange_order_id(&self) -> &str {
        &self.channel.exchange_order_id
    }
    #[getter]
    fn extra(&self, py: Python<'_>) -> PyResult<Py<PyDict>> {
        self.channel.fields(py)
    }
    #[getter]
    fn value_conversion(&self, py: Python<'_>) -> PyResult<Option<Py<PyAny>>> {
        evidence(py, &self.row.2 .1)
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
        let ((symbol, id), (direction, _, volume, price, status, ..), _) = &self.row;
        format!("Order(id={id}, symbol={symbol}, {direction} {volume} @ {price}, status={status})")
    }
}

#[pyclass(frozen, name = "Trade", module = "axile.server._native._trading")]
pub(super) struct PyTrade {
    pub row: TradeRow,
    channel: Channel,
}

impl From<TradeRow> for PyTrade {
    fn from(row: TradeRow) -> Self {
        Self {
            row,
            channel: Channel::default(),
        }
    }
}

snapshot! { PyTrade {
    symbol: str = (0,0),
    trading_day: str = (0,1),
    exchange_id: str = (0,2),
    trade_id: str = (0,3),
    order_id: str = (1,0),
    trade_time: str = (1,1),
    trade_volume: f64 = (1,2),
    trade_price: f64 = (1,3),
    trade_value: f64 = (1,4),
    raw: str = (2,0),
    direction: str = (2,2),
    offset: str = (2,3),
    position_side: str = (2,4),
    timestamp: Option<i64> = (2,5),
    client_order_id: str = (2,6),
    commission: Option<f64> = (2,7),
    commission_asset: str = (2,8),
    hedge_flag: str = (2,9),
    order_sys_id: str = (2,10),
    offset_flag: str = (2,11),
} [account_id, native_symbol, exchange_order_id, value_conversion, extra]
    #[new]
    #[allow(clippy::too_many_arguments)]
    #[pyo3(signature = (trade_id, symbol="", order_id="", trade_time=None, trade_volume=0., trade_price=0.,
        direction="", offset="", trading_day="", exchange_id="", position_side="", timestamp=None, hedge_flag="",
        offset_flag="", order_sys_id="", account_id=None, native_symbol="", exchange_order_id="", client_order_id="",
        commission=None, commission_asset="", *, trade_value=None, raw="", value_conversion=None, extra=None, **attributes))]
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
        extra: Option<&Bound<'_, PyDict>>,
        attributes: Option<&Bound<'_, PyDict>>,
    ) -> PyResult<Self> {
        let (channel, raw) = Channel::capture(
            py,
            "trade",
            raw.into(),
            account_id,
            native_symbol.into(),
            exchange_order_id.into(),
            extra,
            attributes,
        )?;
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
        let info = (
            raw,
            conversion(py, value_conversion)?,
            direction.into(),
            offset.into(),
            position_side.into(),
            timestamp,
            client_order_id.into(),
            commission,
            commission_asset.into(),
            hedge_flag.into(),
            order_sys_id.into(),
            offset_flag.into(),
        );
        Ok(Self {
            row: (key, fill, info),
            channel,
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
    // 比较入账事实，渠道私有的回调上下文不随历史快照下发。
    fn __eq__(&self, other: &Self) -> bool {
        self.row == other.row && self.channel.account_id == other.channel.account_id
    }
    fn with_order_id(&self, py: Python<'_>, order_id: String) -> Self {
        let mut row = self.row.clone();
        row.1 .0 = order_id;
        Self {
            row,
            channel: self.channel.clone_ref(py),
        }
    }
    #[getter]
    fn account_id(&self) -> Option<&str> {
        self.channel.account_id.as_deref()
    }
    #[getter]
    fn native_symbol(&self) -> &str {
        &self.channel.native_symbol
    }
    #[getter]
    fn exchange_order_id(&self) -> &str {
        &self.channel.exchange_order_id
    }
    #[getter]
    fn extra(&self, py: Python<'_>) -> PyResult<Py<PyDict>> {
        self.channel.fields(py)
    }
    #[getter]
    fn value_conversion(&self, py: Python<'_>) -> PyResult<Option<Py<PyAny>>> {
        evidence(py, &self.row.2 .1)
    }
    fn __repr__(&self) -> String {
        let ((symbol, _, _, id), (order, _, qty, price, _), _) = &self.row;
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
