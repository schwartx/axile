//! Built-in C ABI plugin for Python SDKs. No Python object crosses the ABI.
mod events;
mod request;
mod rows;

use crate::runtime::{codec, ledger::OrderData};
use axile_broker_abi::*;
use axile_storage::python::json_to_py;
use events::{Events, Permit};
use pyo3::{
    exceptions::{PyRuntimeError, PyValueError},
    prelude::*,
    types::PyDict,
};
use serde_json::{json, Value};
use std::{
    ffi::c_void,
    sync::{Mutex, RwLock},
};

type Handle = *mut c_void;
struct Adapter {
    broker: Py<PyAny>,
    events: Py<Events>,
    market_only: bool,
}

pub(crate) fn registration(
    target: &str,
) -> crate::runtime::Result<(crate::broker_registry::Entry, Value)> {
    let info = Python::attach(|py| {
        let data = py
            .import("axile.brokers.python")?
            .call_method1("manifest", (target,))?;
        codec::payload(&data)
    })?;
    if info.is_null() {
        return Err(crate::runtime::Error::invalid(format!(
            "未安装交易接口 {target}"
        )));
    }
    Ok((
        crate::broker_registry::Entry::Linked(axile_broker_init),
        info,
    ))
}

unsafe extern "C" fn axile_broker_init() -> *const AxBrokerApi {
    static TABLE: AxBrokerApi = AxBrokerApi {
        abi_version: AX_BROKER_ABI,
        struct_size: size_of::<AxBrokerApi>() as u32,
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

fn report(_py: Python<'_>, call: &AxCall, error: PyErr) {
    let mut info = crate::runtime::Error::from(error).details;
    if info["message"].is_null() {
        info["message"] = json!("Python 交易接口调用失败");
    }
    unsafe {
        call.error.unwrap()(call.ctx, s(&info.to_string()));
    }
}

unsafe extern "C" fn create(host: *const AxHost, config: AxStr, call: *const AxCall) -> Handle {
    Python::attach(|py| {
        let make = || -> PyResult<_> {
            let events = Py::new(py, Events(RwLock::new(Some(*host))))?;
            let spec = json_arg(&config)?;
            let kind = spec["broker_type"]
                .as_str()
                .ok_or_else(|| PyValueError::new_err("缺少交易接口标识"))?;
            let plugin = py
                .import("axile.brokers")?
                .call_method1("get_broker_plugin", (kind,))?;
            let mut data = spec["account_config"].clone();
            if spec["market_only"] == true {
                let source = plugin
                    .call_method1("configure_market_data", (json_to_py(py, &data)?,))?
                    .call_method0("open")?;
                return Ok(Box::into_raw(Box::new(Adapter {
                    broker: source.unbind(),
                    events,
                    market_only: true,
                }))
                .cast::<c_void>());
            }
            data["broker_type"] = json!(kind);
            let cfg = py.import("axile.shared.serialization")?.call_method1(
                "parse_input",
                (
                    plugin.getattr("account_config_model")?,
                    json_to_py(py, &data)?,
                ),
            )?;
            let b = plugin.call_method1("create_broker", (cfg,))?;
            let wire = || -> PyResult<()> {
                let sink = events.bind(py);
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
                if b.hasattr("bind_account")? {
                    b.call_method1(
                        "bind_account",
                        (spec["account_id"].as_i64(), spec["market"].as_str()),
                    )?;
                }
                Ok(())
            };
            let broker = wire().map(|_| b);
            match broker {
                Ok(b) => Ok(Box::into_raw(Box::new(Adapter {
                    broker: b.unbind(),
                    events,
                    market_only: false,
                }))
                .cast()),
                Err(error) => {
                    *events.get().0.write().unwrap() = None;
                    Err(error)
                }
            }
        };
        make().unwrap_or_else(|e| {
            report(py, &*call, e);
            std::ptr::null_mut()
        })
    })
}
unsafe extern "C" fn destroy(handle: Handle) {
    let adapter = Box::from_raw(handle.cast::<Adapter>());
    Python::attach(move |py| {
        *adapter.events.get().0.write().unwrap() = None;
        if let Err(error) = adapter.broker.call_method0(py, "close") {
            error.write_unraisable(py, None);
        }
        drop(adapter);
    });
}

unsafe fn invoke(
    handle: Handle,
    call: *const AxCall,
    f: impl FnOnce(&Bound<'_, PyAny>, &AxCall) -> PyResult<()>,
) -> i32 {
    let adapter = &*handle.cast::<Adapter>();
    Python::attach(|py| match f(adapter.broker.bind(py), &*call) {
        Ok(()) => 0,
        Err(error) => {
            report(py, &*call, error);
            -1
        }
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
    invoke(handle, call, |broker, call| {
        let py = broker.py();
        let options = PyDict::new(py);
        options.set_item("instrument", text(&r.instrument)?)?;
        options.set_item("offset_flag", text(&r.offset)?)?;
        options.set_item("position_side", text(&r.position_side)?)?;
        options.set_item("reduce_only", r.reduce_only != 0)?;
        options.set_item("execution_id", text(&r.execution_id)?)?;
        let direction = codec::member(py, "OrderDirection", text(&r.direction)?)?;
        let kind = codec::member(py, "OrderType", text(&r.order_type)?)?;
        let value = authorized(py, call, |permit| {
            broker.call_method(
                "send_order",
                (permit, text(&r.symbol)?, direction, kind, r.volume, r.price),
                Some(&options),
            )
        })?;
        rows::order(value.cast::<OrderData>()?.get(), |row| {
            call.receipt.unwrap()(call.ctx, row)
        })
    })
}

unsafe extern "C" fn send_cancel(
    handle: Handle,
    r: *const AxCancelRequest,
    call: *const AxCall,
) -> i32 {
    let r = &*r;
    invoke(handle, call, |broker, call| {
        let ok = authorized(broker.py(), call, |permit| {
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
            call.error.unwrap()(
                call.ctx,
                s(r#"{"message":"柜台拒绝撤单","cancel_rejected":true}"#),
            );
        }
        Ok(())
    })
}
