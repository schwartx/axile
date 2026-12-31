//! Shared plugin protocol for live execution and standalone simulation.
mod loader;
mod router;
pub mod task;
use crate::runtime::{Error, Result};
use abi::*;
use axile_accounting::engine::{Failure, OrderView, PositionView};
pub use axile_plugin_sys as abi;
pub use loader::{catalog, set_paths, Plan};
pub use router::Router;
use std::{
    cell::Cell,
    ffi::c_void,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
};

static SEQUENCE: AtomicU64 = AtomicU64::new(1);
thread_local! {
 static TOKEN:Cell<u64>=const {Cell::new(0)};
 static OUTPUT:Cell<Option<Request>>=const {Cell::new(None)};
}
unsafe extern "C" fn submit(token: u64, request: *const Request) -> i32 {
    if token == 0 || TOKEN.get() != token {
        return STALE;
    }
    if request.is_null() || (*request).size < std::mem::size_of::<Request>() as u32 {
        return INVALID;
    }
    let r = *request;
    if !(QUOTE..=FINISH).contains(&r.op) {
        return UNSUPPORTED;
    }
    if !r.quantity.is_finite()
        || r.quantity < 0.
        || !r.deadline.is_finite()
        || r.deadline < 0.
        || (r.op == LIMIT || r.op == REPLACE && r.market == 0)
            && (!r.price.is_finite() || r.price <= 0.)
    {
        return INVALID;
    }
    TOKEN.set(0);
    OUTPUT.set(Some(r));
    0
}
unsafe extern "C" fn extension(token: u64, _: u32, _: u32, _: *mut *const c_void) -> i32 {
    if token == 0 || TOKEN.get() != token {
        STALE
    } else {
        UNSUPPORTED
    }
}
static HOST: Host = Host {
    abi: ABI,
    size: std::mem::size_of::<Host>() as u32,
    request: Some(submit),
    extension: Some(extension),
};
pub struct Instance {
    plan: Arc<Plan>,
    ptr: *mut c_void,
    expected: Option<(u64, u32)>,
}
// The v1 contract allows thread migration. Only &mut self can enter the plugin.
unsafe impl Send for Instance {}
impl Instance {
    pub fn new(plan: Arc<Plan>, symbol: &str, rules: &[u8]) -> Result<Self> {
        let ptr = unsafe {
            plan.api.create.unwrap()(
                Bytes::new(&plan.params),
                Bytes::new(symbol.as_bytes()),
                Bytes::new(rules),
            )
        };
        if ptr.is_null() {
            return Err(Error::invalid("创建原生插件实例失败"));
        }
        Ok(Self {
            plan,
            ptr,
            expected: Some((0, START)),
        })
    }
    pub fn step(&mut self, event: &Event) -> Result<(u64, Request)> {
        if self.expected != Some((event.ticket, event.op)) {
            return Err(Error::invalid("插件票据失效"));
        }
        self.expected = None;
        let token = SEQUENCE.fetch_add(1, Ordering::Relaxed);
        TOKEN.set(token);
        let result = unsafe { self.plan.api.on_event.unwrap()(self.ptr, &HOST, token, event) };
        TOKEN.set(0);
        let output = OUTPUT.take();
        if result != 0 {
            return Err(Error::invalid(format!("插件回调失败 {result}")));
        }
        let r = output.ok_or_else(|| Error::invalid("插件未提交后续动作"))?;
        if r.op != FINISH {
            self.expected = Some((token, r.op));
        }
        Ok((token, r))
    }
}
impl Drop for Instance {
    fn drop(&mut self) {
        unsafe {
            if self.expected.is_some() {
                self.plan.api.stop.unwrap()(self.ptr);
            }
            self.plan.api.destroy.unwrap()(self.ptr);
        }
    }
}
pub fn progress(e: &mut Event, p: PositionView) {
    let (initial, target, start, buy, closing, clearing) = p.1;
    e.initial = initial;
    e.target = target;
    e.start = start;
    e.buy = buy.into();
    e.closing = closing.into();
    e.clearing = clearing.into();
    (e.filled, e.pending, e.remaining, e.available) = (p.2 .0, p.2 .1, p.2 .2, p.2 .3);
    e.finished = p.2 .4.into();
    if let Some((a, b, c, d, f)) = p.0 {
        e.position = [a, b, c, d, f];
        e.confirmed = 1
    }
}
pub fn order(e: &mut Event, o: &OrderView) {
    put(&mut e.status, o.1);
    (e.quantity, e.filled, e.pending, e.price, e.initial_price) = (o.2, o.3, o.4, o.5, o.6);
}
pub fn failure(e: &mut Event, f: &Failure) {
    put(&mut e.code, &f.code);
    put(&mut e.message, &f.message);
    e.blocked = f.blocked.into();
    e.retry_after = f.retry_after.unwrap_or(-1.);
}
pub fn receipt(
    e: &mut Event,
    status: &str,
    handle: u64,
    trade: Option<&axile_accounting::activity::TradeRow>,
) {
    put(&mut e.status, status);
    e.handle = handle;
    if let Some(t) = trade {
        e.quantity = t.1 .2;
        e.price = t.1 .3;
    }
}
