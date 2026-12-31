//! Python algorithm plugin. Only this library speaks both PyO3 and the C ABI.
//! Python owns the event loop. No Python object crosses the plugin boundary.
use axile_plugin_sys::*;
use pyo3::{prelude::*, types::PyBytes};
use serde_json::{json, Value};
use std::{
    ffi::{c_char, c_void},
    panic::catch_unwind,
};

const MODULE: &str = "axile.algorithms.core.adapter";
const RESIDENT_MODULE: &str = "axile.algorithms.resident";
unsafe fn module(params: Bytes) -> &'static str {
    if serde_json::from_slice::<Value>(params.read()).is_ok_and(|v| v["resident"].is_object()) {
        RESIDENT_MODULE
    } else {
        MODULE
    }
}
struct Instance(Py<PyAny>);

// Only the wake capability survives the callback. It never carries a request.
#[pyclass(frozen)]
struct Wake {
    id: u64,
    signal: unsafe extern "C" fn(u64) -> i32,
}
#[pymethods]
impl Wake {
    fn __call__(&self) -> bool {
        unsafe { (self.signal)(self.id) == 0 }
    }
}

unsafe fn resolve(params: Bytes) -> PyResult<bool> {
    if module(params) == RESIDENT_MODULE {
        return Ok(false);
    }
    Python::attach(|py| {
        py.import(MODULE)?
            .call_method1("validate", (PyBytes::new(py, params.read()),))?
            .extract()
    })
}

unsafe extern "C" fn validate(params: Bytes, msg: *mut c_char, len: usize) -> i32 {
    catch_unwind(|| match resolve(params) {
        Ok(_) => 0,
        Err(e) => {
            if !msg.is_null() && len > 0 {
                put(std::slice::from_raw_parts_mut(msg, len), &e.to_string());
            }
            INVALID
        }
    })
    .unwrap_or(FAILED)
}

/// # Safety
/// The host supplies validated, borrowed parameter bytes.
#[no_mangle]
pub unsafe extern "C" fn axile_algorithm_features(params: Bytes) -> u32 {
    catch_unwind(|| resolve(params).map(u32::from).unwrap_or(u32::MAX)).unwrap_or(u32::MAX)
}

unsafe extern "C" fn create(params: Bytes, symbol: Bytes, rules: Bytes) -> *mut c_void {
    catch_unwind(|| {
        Python::attach(|py| -> PyResult<_> {
            let args = (
                PyBytes::new(py, params.read()),
                PyBytes::new(py, symbol.read()),
                PyBytes::new(py, rules.read()),
            );
            let session = py.import(module(params))?.getattr("Session")?.call1(args)?;
            Ok(Box::into_raw(Box::new(Instance(session.unbind()))).cast())
        })
    })
    .ok()
    .and_then(Result::ok)
    .unwrap_or(std::ptr::null_mut())
}
fn event(e: &Event, data: &[u8]) -> Value {
    // Price snapshots can contain NaN. Preserve the host encoding for
    // Python's decoder rather than normalizing those values to null.
    let payload = std::str::from_utf8(data).unwrap_or_default();
    json!({
        "id": e.request_id,"handle":e.handle,"status":text(&e.status),"code":text(&e.code),
        "message":text(&e.message),"blocked":e.blocked!=0,"retry":(e.retry_after>=0.).then_some(e.retry_after),
        "now":e.now,"tick":e.tick,"setup":[e.initial,e.target,e.start,e.buy!=0,e.closing!=0,e.clearing!=0],
        "progress":[e.filled,e.pending,e.remaining,e.available,e.finished!=0],
        "position":(e.confirmed!=0).then_some(e.position),"order":[e.quantity,e.filled,e.pending,e.price,e.initial_price],
        "market_trade":[e.timestamp,e.price,e.quantity,e.buyer_maker!=0],
        "volume":e.volume,"stream":e.stream,"quote":e.quote_id,"data":payload,"more":e.more!=0
    })
}
unsafe fn send(host: &Host, token: u64, v: &Value) -> i32 {
    let id = v["id"].as_u64().unwrap_or_default();
    let op = match v["op"].as_str().unwrap_or_default() {
        "withdraw" => {
            let rc = host.withdraw.unwrap()(token, id);
            // Delivery can race a cancellation on the asyncio thread.
            return if rc == STALE { 0 } else { rc };
        }
        "release" => return host.quote_release.unwrap()(token, id),
        "resident" => RESIDENT,
        "quote" => QUOTE,
        "progress" => PROGRESS,
        "order" => ORDER,
        "orders" => ORDERS,
        "trades" => TRADES,
        "limit" => LIMIT,
        "market" => MARKET,
        "cancel" => CANCEL,
        "prepare" => PREPARE_REPLACE,
        "replace" => REPLACE,
        "wait_order" => WAIT_ORDER,
        "wait_quote" => WAIT_QUOTE,
        "timer" => TIMER,
        "trade" => TRADE,
        "open" => STREAM_OPEN,
        "close" => STREAM_CLOSE,
        "market_trade" => MARKET_TRADE,
        "volume" => VOLUME,
        "memory" => MEMORY,
        "clock" => CLOCK,
        "direct" => DIRECT,
        "protected" => PROTECTED,
        "protect_position" => PROTECT_POSITION,
        "cancel_protection" => CANCEL_PROTECTION,
        "conditional_detail" => CONDITIONAL_DETAIL,
        "exercise" => EXERCISE,
        "finish" if v["recovery"] == true => return RECOVERY,
        "finish" => FINISH,
        _ => return INVALID,
    };
    let mut r = Request {
        op,
        request_id: id,
        handle: v["handle"].as_u64().unwrap_or_default(),
        quote_id: v["quote"].as_u64().unwrap_or_default(),
        stream: v["stream"].as_u64().unwrap_or_default(),
        details: matches!(op, ORDER | QUOTE | WAIT_QUOTE).into(),
        market: (v["market"] == true).into(),
        retain: (v["retain"] == true).into(),
        or_quote: (v["or_quote"] == true).into(),
        blocked: (v["blocked"] == true).into(),
        has_quantity: (!v["quantity"].is_null()).into(),
        quantity: v["quantity"].as_f64().unwrap_or_default(),
        price: v["price"].as_f64().unwrap_or_default(),
        has_retry_after: (!v["retry"].is_null()).into(),
        retry_after: v["retry"].as_f64().unwrap_or_default(),
        ..Request::until(v["deadline"].as_f64())
    };
    put(&mut r.code, v["code"].as_str().unwrap_or_default());
    put(&mut r.message, v["message"].as_str().unwrap_or_default());
    let data = v.get("data").map(Value::to_string).unwrap_or_default();
    host.submit.unwrap()(token, &r, Bytes::new(data.as_bytes()))
}
unsafe extern "C" fn step(
    ptr: *mut c_void,
    h: *const Host,
    token: u64,
    e: *const Event,
    data: Bytes,
) -> i32 {
    catch_unwind(|| {
        if h.is_null()
            || e.is_null()
            || (*h).abi != ABI
            || (*h).size < size_of::<Host>() as u32
            || (*e).size < size_of::<Event>() as u32
        {
            return INVALID;
        }
        let host = &*h;
        let e = &*e;
        let wake = if e.op == START {
            let id = host.waker.unwrap()(token);
            (id != 0).then(|| Wake {
                id,
                signal: host.wake.unwrap(),
            })
        } else {
            None
        };
        let actions = Python::attach(|py| -> PyResult<String> {
            let session = (*ptr.cast::<Instance>()).0.bind(py);
            let payload = if e.op == RESIDENT {
                String::from_utf8_lossy(data.read()).into_owned()
            } else {
                event(e, data.read()).to_string()
            };
            session.call_method1("drive", (payload, wake))?.extract()
        });
        let Ok(actions) = actions else { return FAILED };
        let Ok(batch) = serde_json::from_str::<Vec<Value>>(&actions) else {
            return INVALID;
        };
        for action in batch {
            let rc = send(host, token, &action);
            if rc != 0 {
                return rc;
            }
        }
        0
    })
    .unwrap_or(FAILED)
}
unsafe extern "C" fn stop(ptr: *mut c_void) {
    let _ = catch_unwind(|| {
        Python::attach(|py| {
            let _ = (*ptr.cast::<Instance>()).0.call_method0(py, "close");
        })
    });
}
unsafe extern "C" fn destroy(ptr: *mut c_void) {
    let _ = catch_unwind(|| {
        Python::attach(|py| {
            let instance = Box::from_raw(ptr.cast::<Instance>());
            let _ = instance.0.call_method0(py, "close");
        })
    });
}
/// # Safety
/// The supplied table is writable up to its declared capacity.
#[no_mangle]
pub unsafe extern "C" fn axile_plugin_init(out: *mut Plugin) -> i32 {
    if out.is_null() || (*out).abi != ABI || (*out).size < size_of::<Plugin>() as u32 {
        return INVALID;
    }
    *out = Plugin {
        abi: ABI,
        size: size_of::<Plugin>() as u32,
        id: Bytes::new(b"axile.algorithm.python"),
        version: Bytes::new(env!("CARGO_PKG_VERSION").as_bytes()),
        validate: Some(validate),
        create: Some(create),
        on_event: Some(step),
        stop: Some(stop),
        destroy: Some(destroy),
    };
    0
}
