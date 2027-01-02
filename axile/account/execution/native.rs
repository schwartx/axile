//! Shared plugin protocol for live execution and standalone simulation.
pub mod algorithm;
mod loader;
mod router;
use crate::runtime::{price::PriceData, Error, Result};
use abi::*;
use axile_accounting::engine::{Failure, OrderView, PositionView};
pub use axile_plugin_sys as abi;
pub use loader::{
    catalog, resident_catalog, set_adapter, set_paths, validate_resident, Batch, Plan,
};
pub(in crate::runtime) use router::Plans;
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    ffi::c_void,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, LazyLock, Mutex,
    },
};

static SEQUENCE: AtomicU64 = AtomicU64::new(1);
// A wake id conveys no request authority. The registry holds no leg, plugin
// or ledger pointer and is retired before the plugin receives stop/destroy.
static WAKES: LazyLock<Mutex<HashMap<u64, Arc<Signal>>>> = LazyLock::new(Default::default);
struct Signal {
    instance: u64,
    pending: Arc<Mutex<std::collections::BTreeSet<u64>>>,
    notify: Arc<tokio::sync::Notify>,
}
struct WakeRegistration(u64);
impl Drop for WakeRegistration {
    fn drop(&mut self) {
        WAKES.lock().unwrap().remove(&self.0);
    }
}
unsafe extern "C" fn waker(token: u64) -> u64 {
    let mut id = 0;
    scoped(token, |c| {
        id = c.wake_id;
        c.armed = id != 0;
        0
    });
    id
}
unsafe extern "C" fn wake(id: u64) -> i32 {
    let wakes = WAKES.lock().unwrap();
    let Some(signal) = wakes.get(&id).cloned() else {
        return STALE;
    };
    drop(wakes);
    if signal.pending.lock().unwrap().insert(signal.instance) {
        signal.notify.notify_one();
    }
    0
}
struct Evidence {
    price: PriceData,
    refs: usize,
}
// Transfer the live ids into the callback scope. No plugin can retain a Rust
// reference, and no driver/ledger lock is held while foreign code is running.
#[derive(Default)]
struct Callback {
    token: u64,
    ids: HashSet<u64>,
    quotes: HashMap<u64, Evidence>,
    actions: Vec<Action>,
    sealed: bool,
    resident: bool,
    wake_id: u64,
    armed: bool,
}
enum Action {
    Submit(Box<Request>, serde_json::Value, Option<Box<PriceData>>),
    Withdraw(u64),
}
thread_local! {
    static CALLBACK: RefCell<Callback> = RefCell::default();
}
fn scoped(token: u64, f: impl FnOnce(&mut Callback) -> i32) -> i32 {
    CALLBACK.with_borrow_mut(|c| {
        if token == 0 || c.token != token || c.sealed {
            STALE
        } else {
            f(c)
        }
    })
}
unsafe extern "C" fn submit(token: u64, request: *const Request, json: Bytes) -> i32 {
    scoped(token, |c| {
        if c.actions.len() >= 4096 {
            return FAILED;
        }
        if request.is_null() || (*request).size < std::mem::size_of::<Request>() as u32 {
            return INVALID;
        }
        let data = if json.len == 0 {
            serde_json::Value::Null
        } else {
            if !matches!(
                (*request).op,
                TIMER | MEMORY | TRACE | EXERCISE | DIRECT | RESIDENT
            ) || json.data.is_null()
                || json.len > 1_048_576
            {
                return INVALID;
            }
            match serde_json::from_slice::<serde_json::Value>(json.read()) {
                Ok(v) if v.is_object() && v.get("plugin").is_none() => v,
                _ => return INVALID,
            }
        };
        enqueue(c, *request, data)
    })
}
fn enqueue(c: &mut Callback, r: Request, data: serde_json::Value) -> i32 {
    let id = r.request_id;
    if id == 0 || c.ids.contains(&id) || c.ids.len() >= 4096 {
        return INVALID;
    }
    if c.resident {
        if r.op != RESIDENT || !data.is_object() || r.quote_id != 0 {
            return UNSUPPORTED;
        }
    } else if !matches!(r.op, QUOTE..=EXERCISE | DIRECT) {
        return UNSUPPORTED;
    }
    if !r.valid_input() {
        return INVALID;
    }
    // Pin on acceptance. C may release its last reference before callback return.
    let quote = if r.quote_id == 0 {
        None
    } else {
        if !matches!(r.op, LIMIT | MARKET | DIRECT | REPLACE) {
            return INVALID;
        }
        let Some(q) = c.quotes.get(&r.quote_id) else {
            return STALE;
        };
        Some(Box::new(q.price.clone()))
    };
    c.sealed = r.op == FINISH;
    c.ids.insert(id);
    c.actions.push(Action::Submit(Box::new(r), data, quote));
    0
}
unsafe extern "C" fn withdraw(token: u64, id: u64) -> i32 {
    scoped(token, |c| {
        if c.actions.len() >= 4096 {
            return FAILED;
        }
        if !c.ids.remove(&id) {
            return STALE;
        }
        // A request dropped before callback return must never reach the broker.
        if let Some(i) = c
            .actions
            .iter()
            .position(|a| matches!(a, Action::Submit(r,..) if r.request_id == id))
        {
            c.actions.remove(i);
        } else {
            c.actions.push(Action::Withdraw(id));
        }
        0
    })
}
unsafe extern "C" fn quote_retain(token: u64, id: u64) -> i32 {
    scoped(token, |c| {
        let Some(q) = c.quotes.get_mut(&id) else {
            return STALE;
        };
        let Some(refs) = q.refs.checked_add(1) else {
            return FAILED;
        };
        q.refs = refs;
        0
    })
}
unsafe extern "C" fn quote_release(token: u64, id: u64) -> i32 {
    scoped(token, |c| {
        let Some(q) = c.quotes.get_mut(&id) else {
            return STALE;
        };
        q.refs -= 1;
        if q.refs == 0 {
            c.quotes.remove(&id);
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
    submit: Some(submit),
    withdraw: Some(withdraw),
    extension: Some(extension),
    quote_retain: Some(quote_retain),
    quote_release: Some(quote_release),
    waker: Some(waker),
    wake: Some(wake),
};
pub struct Instance {
    plan: Arc<Plan>,
    ptr: *mut c_void,
    ids: HashSet<u64>,
    quotes: HashMap<u64, Evidence>,
    finished: bool,
    wake: Option<WakeRegistration>,
    armed: bool,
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
            quotes: HashMap::new(),
            finished: false,
            wake: None,
            armed: false,
        })
    }
    fn register(&mut self, leg: &super::driver::Leg) {
        let id = SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let signal = Arc::new(Signal {
            instance: leg.api.owner().instance.get(),
            pending: leg.run.signalled.clone(),
            notify: leg.run.control.wake.clone(),
        });
        WAKES.lock().unwrap().insert(id, signal);
        self.wake = Some(WakeRegistration(id));
    }
    fn expose_quote(&mut self, price: PriceData) -> u64 {
        let id = SEQUENCE.fetch_add(1, Ordering::Relaxed);
        self.quotes.insert(id, Evidence { price, refs: 1 });
        id
    }
    pub(in crate::runtime) fn resident_event(
        &mut self,
        time_us: i64,
        data: &serde_json::Value,
        deadline: (&crate::runtime::clock::Clock, i64),
    ) -> Result<Vec<(u64, serde_json::Value)>> {
        let event = Event {
            op: RESIDENT,
            timestamp: time_us,
            now: time_us as f64 / 1_000_000.,
            ..Default::default()
        };
        let batch = self.step(&event, &serde_json::to_vec(data)?, Some(deadline))?;
        self.ids.clear();
        // 常驻命令只在本次回调返回后串行执行。回调内撤回的请求没有副作用。
        let mut submitted = Vec::new();
        for action in batch {
            match action {
                Action::Submit(r, v, _) => submitted.push((r.request_id, v)),
                Action::Withdraw(id) => submitted.retain(|(key, _)| *key != id),
            }
        }
        Ok(submitted)
    }

    fn step(
        &mut self,
        event: &Event,
        data: &[u8],
        deadline: Option<(&crate::runtime::clock::Clock, i64)>,
    ) -> Result<Vec<Action>> {
        if !matches!(event.op, START | WAKE | RESIDENT) && !self.ids.remove(&event.request_id) {
            return Err(Error::invalid("插件请求已失效"));
        }
        let token = SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let previous = CALLBACK.replace(Callback {
            token,
            resident: event.op == RESIDENT,
            wake_id: if event.op == START {
                self.wake.as_ref().map_or(0, |w| w.0)
            } else {
                0
            },
            ids: std::mem::take(&mut self.ids),
            quotes: std::mem::take(&mut self.quotes),
            ..Default::default()
        });
        let result = unsafe {
            self.plan.api.on_event.unwrap()(self.ptr, &HOST, token, event, Bytes::new(data))
        };
        let callback = CALLBACK.replace(previous);
        if result == RECOVERY {
            let mut error = Error::internal("算法插件异常，账户会话需要恢复");
            error.details["requires_session_recovery"] = true.into();
            return Err(error);
        }
        if result != 0 {
            return Err(Error::invalid(format!("插件回调失败 {result}")));
        }
        // 外部代码只产生提案。超时后丢弃整批动作，不能先下单再报告超时。
        if deadline.is_some_and(|(clock, end)| clock.time_us() >= end) {
            return Err(Error::unavailable("插件回调超时"));
        }
        self.ids = callback.ids;
        self.quotes = callback.quotes;
        self.armed |= callback.armed;
        if event.op != RESIDENT && self.ids.is_empty() && !self.armed {
            return Err(Error::invalid("插件没有挂起请求且未结束"));
        }
        Ok(callback.actions)
    }
}
impl Drop for Instance {
    fn drop(&mut self) {
        self.wake.take();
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
