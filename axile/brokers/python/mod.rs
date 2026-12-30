//! The Python SDK adapter is a standalone broker plugin.
mod events;
mod request;
mod rows;

use axile_broker_abi::*;
use events::{Events, Permit};
use pyo3::{
    exceptions::{PyRuntimeError, PyValueError},
    prelude::*,
    types::{PyDict, PyTuple},
};
use serde_json::{json, Value};
use std::{
    ffi::c_void,
    sync::{Mutex, RwLock},
};

type Handle = *mut c_void;
struct Adapter {
    broker: Py<PyAny>,
    events: Option<Py<Events>>,
}

const _: AxBrokerInit = Some(axile_broker_init);

#[no_mangle]
pub extern "C" fn axile_broker_init() -> *const AxBrokerApi {
    static TABLE: AxBrokerApi = AxBrokerApi {
        abi_version: AX_BROKER_ABI,
        struct_size: size_of::<AxBrokerApi>() as u32,
        host_size: std::mem::size_of::<AxHost>() as u32,
        mark_size: std::mem::size_of::<AxMark>() as u32,
        market_trade_size: std::mem::size_of::<AxMarketTrade>() as u32,
        wallet_update_size: std::mem::size_of::<AxWalletUpdate>() as u32,
        wallet_balance_size: std::mem::size_of::<AxWalletBalance>() as u32,
        wallet_position_size: std::mem::size_of::<AxWalletPosition>() as u32,
        order_size: std::mem::size_of::<AxOrder>() as u32,
        trade_size: std::mem::size_of::<AxTrade>() as u32,
        cancel_size: std::mem::size_of::<AxCancelRequest>() as u32,
        identity_size: std::mem::size_of::<AxIdentity>() as u32,
        identity_field_size: std::mem::size_of::<AxIdentityField>() as u32,
        create: Some(create),
        destroy: Some(destroy),
        request: Some(request::query),
        send_order: Some(send_order),
        send_cancel: Some(send_cancel),
    };
    &TABLE
}

fn s(value: &str) -> AxStr {
    AxStr::borrow(value)
}
fn text(value: &AxStr) -> PyResult<&str> {
    unsafe { value.text() }.map_err(PyValueError::new_err)
}
fn json_arg(value: &AxStr) -> PyResult<Value> {
    serde_json::from_str(text(value)?).map_err(|_| PyValueError::new_err("交易接口参数无效"))
}

fn encode(value: &Bound<'_, PyAny>) -> PyResult<String> {
    let encoded = value
        .py()
        .import("msgspec.json")?
        .call_method1("encode", (value,))?;
    let bytes = encoded.cast::<pyo3::types::PyBytes>()?.as_bytes();
    Ok(std::str::from_utf8(bytes)
        .map_err(|e| PyValueError::new_err(e.to_string()))?
        .to_owned())
}

fn decode<'py>(py: Python<'py>, data: &str) -> PyResult<Bound<'py, PyAny>> {
    py.import("msgspec.json")?.call_method1("decode", (data,))
}

fn report(py: Python<'_>, call: &AxCall, error: PyErr, invalid_config: bool) {
    let exc = error.value(py);
    let details = || -> PyResult<String> {
        let info = py
            .import("axile.shared.error_details")?
            .call_method1("exception_details", (exc,))?;
        if invalid_config {
            info.set_item("code", "CONNECTION.INVALID_CONFIG")?;
        } else if error.is_instance_of::<pyo3::exceptions::PyTimeoutError>(py) {
            info.set_item("timed_out", true)?;
        } else if error.is_instance_of::<pyo3::exceptions::PyImportError>(py)
            || error.is_instance_of::<pyo3::exceptions::PyOSError>(py)
        {
            info.call_method1("setdefault", ("code", "CONNECTION.SDK_UNAVAILABLE"))?;
        }
        for key in [
            "not_initialized",
            "trader_disconnected",
            "execution_error",
            "retry_after",
            "observation",
            "requires_session_recovery",
            "order_rejected",
            "cancel_rejected",
            "limited_until",
        ] {
            if let Ok(value) = exc.getattr(key) {
                info.set_item(key, value)?;
            }
        }
        encode(&info)
    };
    let message = details().unwrap_or_else(|_| r#"{"message":"交易接口操作失败"}"#.to_owned());
    unsafe { call.error.unwrap()(call.ctx, s(&message)) }
}

fn bind(b: &Bound<'_, PyAny>, sink: &Bound<'_, Events>, plugin: &Bound<'_, PyAny>) -> PyResult<()> {
    let monitor = b.getattr("connection")?;
    monitor.call_method1("bind", (sink.getattr("observe")?,))?;
    monitor.setattr("progress", sink)?;
    monitor.setattr("on_market_change", sink.getattr("market")?)?;
    b.setattr("events", sink)?;
    b.setattr("order_param_model", plugin.getattr("order_param_model")?)?;
    b.setattr("login_account", plugin.getattr("connect_account")?)?;
    for (target, method) in [
        ("on_order", "order"),
        ("on_trade", "trade"),
        ("on_quote", "quote"),
        ("on_connection", "connection"),
        ("on_account_change", "invalidate"),
    ] {
        b.setattr(target, sink.getattr(method)?)?;
    }
    Ok(())
}

impl Adapter {
    fn close(&self, py: Python<'_>) {
        if let Some(events) = &self.events {
            py.detach(|| *events.get().0.write().unwrap() = None);
        }
        if let Err(error) = self.broker.call_method0(py, "close") {
            error.write_unraisable(py, None);
        }
    }
}

unsafe extern "C" fn create(host: *const AxHost, config: AxStr, call: *const AxCall) -> Handle {
    let mut handle = std::ptr::null_mut();
    invoke(call, |py, reply| {
        let spec = json_arg(&config)?;
        let kind = spec["broker_type"]
            .as_str()
            .ok_or_else(|| PyValueError::new_err("缺少交易接口标识"))?;
        let plugin = py
            .import("axile.brokers.python.registry")?
            .call_method1("get_broker_plugin", (kind,))?;
        let data = decode(py, &spec["account_config"].to_string())?;
        let adapter = if spec["market_only"] == true {
            let source = plugin
                .call_method1("configure_market_data", (data,))?
                .call_method0("open")?;
            Adapter {
                broker: source.unbind(),
                events: None,
            }
        } else {
            data.set_item("broker_type", kind)?;
            let cfg = match py.import("axile.shared.serialization")?.call_method1(
                "parse_input",
                (plugin.getattr("account_config_model")?, data),
            ) {
                Ok(cfg) => cfg,
                Err(error) => {
                    report(py, reply, error, true);
                    return Ok(());
                }
            };
            let events = Py::new(py, Events(RwLock::new(Some(*host))))?;
            let broker = plugin.call_method1("create_broker", (cfg,))?;
            let result = bind(&broker, events.bind(py), &plugin);
            let adapter = Adapter {
                broker: broker.unbind(),
                events: Some(events),
            };
            if let Err(error) = result {
                adapter.close(py);
                return Err(error);
            }
            adapter
        };
        handle = Box::into_raw(Box::new(adapter)).cast::<c_void>();
        Ok(())
    });
    handle
}

unsafe extern "C" fn destroy(handle: Handle) {
    let adapter = Box::from_raw(handle.cast::<Adapter>());
    Python::try_attach(move |py| {
        adapter.close(py);
        drop(adapter);
    });
}

unsafe fn invoke(call: *const AxCall, f: impl FnOnce(Python<'_>, &AxCall) -> PyResult<()>) -> i32 {
    Python::try_attach(|py| match f(py, &*call) {
        Ok(()) => 0,
        Err(error) => {
            report(py, &*call, error, false);
            -1
        }
    })
    .unwrap_or_else(|| {
        (*call).error.unwrap()((*call).ctx, s(r#"{"message":"Python 解释器未启动"}"#));
        -1
    })
}

fn authorized<T>(
    py: Python<'_>,
    call: &AxCall,
    send: impl FnOnce(&Py<Permit>) -> PyResult<T>,
) -> PyResult<T> {
    let permit = Py::new(py, Permit(Mutex::new(Some(*call))))?;
    let result = send(&permit);
    permit.get().0.lock().unwrap().take();
    result
}

unsafe extern "C" fn send_order(
    handle: Handle,
    r: *const AxOrderRequest,
    call: *const AxCall,
) -> i32 {
    let r = &*r;
    invoke(call, |py, call| {
        let broker = (&*handle.cast::<Adapter>()).broker.bind(py);
        let options = PyDict::new(py);
        options.set_item("instrument", text(&r.instrument)?)?;
        options.set_item("offset_flag", text(&r.offset)?)?;
        options.set_item("position_side", text(&r.position_side)?)?;
        options.set_item("reduce_only", r.reduce_only != 0)?;
        options.set_item("execution_id", text(&r.execution_id)?)?;
        let enums = py.import("axile.shared.constants.trading")?;
        let direction = enums
            .getattr("OrderDirection")?
            .call1((text(&r.direction)?,))?;
        let kind = enums.getattr("OrderType")?.call1((text(&r.order_type)?,))?;
        let value = authorized(py, call, |permit| {
            broker.call_method(
                "send_order",
                (permit, text(&r.symbol)?, direction, kind, r.volume, r.price),
                Some(&options),
            )
        })?;
        if value.is_instance_of::<PyTuple>() {
            let (client, exchange, symbol): (&str, &str, &str) = value.extract()?;
            let id = AxOrderIdentity {
                symbol: r.symbol,
                order_id: s(client),
                client_order_id: s(client),
                exchange_order_id: s(exchange),
                native_symbol: s(symbol),
                ..Default::default()
            };
            call.ack.unwrap()(call.ctx, &id);
            return Ok(());
        }
        rows::order(&value, |row| {
            call.receipt.unwrap()(call.ctx, row);
            Ok(())
        })
    })
}

unsafe extern "C" fn send_cancel(
    handle: Handle,
    r: *const AxCancelRequest,
    call: *const AxCall,
) -> i32 {
    let r = &*r;
    invoke(call, |py, call| {
        let broker = (&*handle.cast::<Adapter>()).broker.bind(py);
        let ok = authorized(py, call, |permit| {
            broker
                .call_method1(
                    "send_cancel",
                    (
                        text(&r.symbol)?,
                        text(&r.order_id)?,
                        permit,
                        text(&r.event_id)?,
                    ),
                )?
                .is_truthy()
        })?;
        if !ok {
            let error = PyRuntimeError::new_err("柜台拒绝撤单");
            error.value(py).setattr("cancel_rejected", true)?;
            return Err(error);
        }
        Ok(())
    })
}
