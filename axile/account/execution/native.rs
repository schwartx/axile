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
    cell::RefCell,
    collections::HashSet,
    ffi::c_void,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
};

static SEQUENCE: AtomicU64 = AtomicU64::new(1);
// Transfer the live ids into the callback scope. No plugin can retain a Rust
// reference, and no driver/ledger lock is held while foreign code is running.
#[derive(Default)]
struct Callback {
    token: u64,
    ids: HashSet<u64>,
    actions: Vec<Action>,
    sealed: bool,
}
enum Action {
    Submit(Box<Request>),
    Withdraw(u64),
}
thread_local! {
    static CALLBACK: RefCell<Callback> = RefCell::default();
}
fn scoped(token: u64, f: impl FnOnce(&mut Callback) -> i32) -> i32 {
    CALLBACK.with_borrow_mut(|c| {
        if token == 0 || c.token != token || c.sealed {
            STALE
        } else if c.actions.len() >= 4096 {
            FAILED
        } else {
            f(c)
        }
    })
}
unsafe extern "C" fn request(token: u64, r: *const Request) -> i32 {
    scoped(token, |c| {
        if !c.ids.is_empty() || !c.actions.is_empty() {
            return INVALID;
        }
        // Legacy plugins may have been built before the concurrent tail was added.
        const PREFIX: usize = std::mem::offset_of!(Request, request_id);
        if r.is_null() || ((*r).size as usize) < PREFIX {
            return INVALID;
        }
        let mut legacy = Request::default();
        std::ptr::copy_nonoverlapping(
            r.cast::<u8>(),
            std::ptr::addr_of_mut!(legacy).cast::<u8>(),
            PREFIX,
        );
        legacy.request_id = token;
        let result = enqueue(c, legacy);
        if result == 0 {
            c.sealed = true;
        }
        result
    })
}
unsafe extern "C" fn submit(token: u64, request: *const Request) -> i32 {
    scoped(token, |c| {
        if request.is_null() || (*request).size < std::mem::size_of::<Request>() as u32 {
            return INVALID;
        }
        enqueue(c, *request)
    })
}
fn enqueue(c: &mut Callback, r: Request) -> i32 {
    let id = r.request_id;
    if id == 0 || c.ids.contains(&id) || c.ids.len() >= 4096 || r.quote_scope >= 4096 {
        return INVALID;
    }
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
    c.sealed = r.op == FINISH;
    c.ids.insert(id);
    c.actions.push(Action::Submit(Box::new(r)));
    0
}
unsafe extern "C" fn withdraw(token: u64, id: u64) -> i32 {
    scoped(token, |c| {
        if !c.ids.remove(&id) {
            return STALE;
        }
        // A request dropped before callback return must never reach the broker.
        if let Some(i) = c
            .actions
            .iter()
            .position(|a| matches!(a, Action::Submit(r) if r.request_id == id))
        {
            c.actions.remove(i);
        } else {
            c.actions.push(Action::Withdraw(id));
        }
        0
    })
}
unsafe extern "C" fn extension(token: u64, _: u32, _: u32, _: *mut *const c_void) -> i32 {
    scoped(token, |_| UNSUPPORTED)
}
static HOST: Host = Host {
    abi: ABI,
    size: std::mem::size_of::<Host>() as u32,
    request: Some(request),
    submit: Some(submit),
    withdraw: Some(withdraw),
    extension: Some(extension),
};
pub struct Instance {
    plan: Arc<Plan>,
    ptr: *mut c_void,
    ids: HashSet<u64>,
    finished: bool,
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
            ids: HashSet::new(),
            finished: false,
        })
    }
    fn step(&mut self, event: &Event) -> Result<Vec<Action>> {
        if event.op != START && !self.ids.remove(&event.request_id) {
            return Err(Error::invalid("插件请求已失效"));
        }
        let token = SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let previous = CALLBACK.replace(Callback {
            token,
            ids: std::mem::take(&mut self.ids),
            ..Default::default()
        });
        let result = unsafe { self.plan.api.on_event.unwrap()(self.ptr, &HOST, token, event) };
        let callback = CALLBACK.replace(previous);
        if result != 0 {
            return Err(Error::invalid(format!("插件回调失败 {result}")));
        }
        self.ids = callback.ids;
        if self.ids.is_empty() {
            return Err(Error::invalid("插件没有挂起请求且未结束"));
        }
        Ok(callback.actions)
    }
}
impl Drop for Instance {
    fn drop(&mut self) {
        unsafe {
            if !self.finished {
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
