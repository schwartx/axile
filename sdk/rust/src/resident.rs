//! Safe event interface for resident algorithms and strategies. A callback can
//! enqueue commands, but it cannot retain a host callback, token or pointer.
use crate::{abi::*, Error, Result};
use serde_json::{json, Value};
use std::{
    ffi::{c_char, c_void},
    panic::{catch_unwind, AssertUnwindSafe},
};

pub trait Resident: Sized + Send + 'static {
    const ID: &'static str;
    const VERSION: &'static str;
    fn validate(_params: &Value) -> std::result::Result<(), String> {
        Ok(())
    }
    fn create(symbol: &str, params: Value, rules: Value) -> Result<Self>;
    fn on_event(&mut self, event: &Value, api: &mut TradingApi<'_>) -> Result<()>;
    fn on_stop(&mut self) {}
}

pub struct TradingApi<'a> {
    next: &'a mut u64,
    commands: Vec<(u64, Vec<u8>)>,
}

impl TradingApi<'_> {
    /// A returned id only identifies the request. Inspect its receipt before
    /// assuming a broker order exists. Use a stable intent across restarts.
    pub fn send(&mut self, command: Value) -> Result<u64> {
        let invalid = || Error::blocked("COMMON.PLUGIN.INVALID", "无效常驻请求或命令队列已满");
        if !command["command"].is_string() || self.commands.len() >= 4096 {
            return Err(invalid());
        }
        let data = serde_json::to_vec(&command).map_err(|_| invalid())?;
        if data.len() > 1_048_576 {
            return Err(invalid());
        }
        *self.next = self.next.checked_add(1).ok_or_else(invalid)?;
        self.commands.push((*self.next, data));
        Ok(*self.next)
    }

    pub fn subscribe(&mut self, symbols: &[&str]) -> Result<u64> {
        self.send(json!({"command":"subscribe","symbols":symbols}))
    }
    pub fn unsubscribe(&mut self, symbols: &[&str]) -> Result<u64> {
        self.send(json!({"command":"unsubscribe","symbols":symbols}))
    }
    pub fn assets(&mut self) -> Result<u64> {
        self.send(json!({"command":"assets"}))
    }
    pub fn quote(&mut self, symbol: &str) -> Result<u64> {
        self.send(json!({"command":"quote","symbol":symbol}))
    }
    pub fn send_for(&mut self, symbol: &str, mut command: Value) -> Result<u64> {
        if let Some(obj) = command.as_object_mut() {
            obj.insert("symbol".into(), json!(symbol));
        }
        self.send(command)
    }

    pub fn submit(
        &mut self,
        intent: &str,
        side: &str,
        quantity: f64,
        price: Option<f64>,
        protection: Option<Value>,
    ) -> Result<u64> {
        if price.is_some_and(|p| !p.is_finite()) || !quantity.is_finite() {
            return Err(Error::blocked(
                "COMMON.PLUGIN.INVALID",
                "委托价格或数量无效",
            ));
        }
        self.send(json!({"command":"submit","intent":intent,"side":side,"quantity":quantity,"price":price,"protection":protection}))
    }

    pub fn snapshot(&mut self) -> Result<u64> {
        self.send(json!({"command":"snapshot"}))
    }

    pub fn order(&mut self, order_id: &str) -> Result<u64> {
        self.send(json!({"command":"order","order_id":order_id}))
    }

    pub fn intent(&mut self, intent: &str) -> Result<u64> {
        self.send(json!({"command":"intent","intent":intent}))
    }

    pub fn cancel(&mut self, order_id: &str) -> Result<u64> {
        self.send(json!({"command":"cancel","order_id":order_id}))
    }

    pub fn checkpoint(&mut self, payload: Value) -> Result<()> {
        self.send(json!({"command":"checkpoint","payload":payload}))
            .map(drop)
    }

    pub fn after_timer(&mut self, key: &str, after_us: i64, expires_us: Option<i64>) -> Result<()> {
        self.send(
            json!({"command":"after_timer","key":key,"after_us":after_us,"expires_us":expires_us}),
        )
        .map(drop)
    }
    pub fn trading_timer(&mut self, key: &str, minutes: u32, cutoff_us: i64) -> Result<()> {
        self.send(
            json!({"command":"trading_timer","key":key,"minutes":minutes,"cutoff_us":cutoff_us}),
        )
        .map(drop)
    }
    pub fn cancel_timer(&mut self, key: &str) -> Result<()> {
        self.send(json!({"command":"cancel_timer","key":key}))
            .map(drop)
    }
    pub fn set_timer(&mut self, key: &str, due_us: i64, expires_us: Option<i64>) -> Result<()> {
        self.send(json!({"command":"timer","key":key,"due_us":due_us,"expires_us":expires_us}))
            .map(drop)
    }
}

struct Instance<T> {
    plugin: T,
    serial: u64,
}

unsafe extern "C" fn validate<T: Resident>(
    params: Bytes,
    error: *mut c_char,
    capacity: usize,
) -> i32 {
    catch_unwind(|| {
        let Ok(p) = serde_json::from_slice(params.read()) else {
            return INVALID;
        };
        if let Err(message) = T::validate(&p) {
            if !error.is_null() && capacity > 0 {
                put(std::slice::from_raw_parts_mut(error, capacity), &message);
            }
            return INVALID;
        }
        0
    })
    .unwrap_or(FAILED)
}

unsafe extern "C" fn create<T: Resident>(
    params: Bytes,
    symbol: Bytes,
    rules: Bytes,
) -> *mut c_void {
    catch_unwind(|| {
        let plugin = T::create(
            std::str::from_utf8(symbol.read()).ok()?,
            serde_json::from_slice(params.read()).ok()?,
            serde_json::from_slice(rules.read()).ok()?,
        )
        .ok()?;
        Some(Box::into_raw(Box::new(Instance { plugin, serial: 0 })).cast())
    })
    .ok()
    .flatten()
    .unwrap_or(std::ptr::null_mut())
}

unsafe extern "C" fn step<T: Resident>(
    ptr: *mut c_void,
    h: *const Host,
    token: u64,
    event: *const Event,
    data: Bytes,
) -> i32 {
    catch_unwind(AssertUnwindSafe(|| {
        if h.is_null()
            || event.is_null()
            || ptr.is_null()
            || (*h).abi != ABI
            || (*h).size < std::mem::size_of::<Host>() as u32
            || (*event).size < std::mem::size_of::<Event>() as u32
            || (*event).op != RESIDENT
        {
            return INVALID;
        }
        let Some(submit) = (*h).submit else {
            return INVALID;
        };
        let Ok(input) = serde_json::from_slice(data.read()) else {
            return INVALID;
        };
        let state = &mut *ptr.cast::<Instance<T>>();
        let mut api = TradingApi {
            next: &mut state.serial,
            commands: Vec::new(),
        };
        if let Err(error) = state.plugin.on_event(&input, &mut api) {
            api.commands.clear();
            if api
                .send(json!({"command":"fail","message":error.message}))
                .is_err()
            {
                return FAILED;
            }
        }
        for (request_id, data) in api.commands {
            let r = Request {
                op: RESIDENT,
                request_id,
                ..Default::default()
            };
            let result = submit(token, &r, Bytes::new(&data));
            if result != 0 {
                return result;
            }
        }
        0
    }))
    .unwrap_or(FAILED)
}

unsafe extern "C" fn stop<T: Resident>(ptr: *mut c_void) {
    let _ = catch_unwind(|| (*ptr.cast::<Instance<T>>()).plugin.on_stop());
}
unsafe extern "C" fn destroy<T: Resident>(ptr: *mut c_void) {
    let _ = catch_unwind(|| drop(Box::from_raw(ptr.cast::<Instance<T>>())));
}

/// # Safety
/// The caller supplies a writable ABI v1 plugin table with the declared size.
pub unsafe fn init<T: Resident>(table: *mut Plugin) -> i32 {
    if table.is_null()
        || (*table).abi != ABI
        || (*table).size < std::mem::size_of::<Plugin>() as u32
    {
        return INVALID;
    }
    *table = Plugin {
        abi: ABI,
        size: std::mem::size_of::<Plugin>() as u32,
        id: Bytes::new(T::ID.as_bytes()),
        version: Bytes::new(T::VERSION.as_bytes()),
        validate: Some(validate::<T>),
        create: Some(create::<T>),
        on_event: Some(step::<T>),
        stop: Some(stop::<T>),
        destroy: Some(destroy::<T>),
    };
    0
}

#[macro_export]
macro_rules! export_resident {
    ($ty:ty) => {
        /// # Safety
        /// Called by an ABI v1 host with a writable plugin table.
        #[no_mangle]
        pub unsafe extern "C" fn axile_plugin_init(out: *mut $crate::abi::Plugin) -> i32 {
            unsafe { $crate::resident::init::<$ty>(out) }
        }
    };
}
