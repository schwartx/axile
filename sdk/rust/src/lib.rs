//! Concurrent futures polled exclusively by Axile's clock and execution notices.
use abi::*;
pub use axile_plugin_sys as abi;
pub use futures_util::{join, select_biased, try_join, FutureExt};
use std::{
    collections::HashMap,
    ffi::c_void,
    future::{poll_fn, Future},
    panic::{catch_unwind, AssertUnwindSafe},
    pin::Pin,
    sync::atomic::{AtomicBool, Ordering},
    sync::{Arc, Mutex},
    task::Wake,
    task::{Poll, Waker},
};

#[derive(Debug)]
pub struct Error {
    pub code: String,
    pub message: String,
    pub blocked: bool,
    pub retry_after: Option<f64>,
}
impl Error {
    pub fn blocked(code: &str, message: &str) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            blocked: true,
            retry_after: None,
        }
    }
}
pub type Result<T> = std::result::Result<T, Error>;
struct Slot {
    event: Event,
    serial: u64,
    pending: HashMap<u64, (Waker, Option<Event>)>,
    outgoing: Vec<(u64, Option<Request>)>,
}

// Dropping a losing select branch withdraws only its own request. A completion
// already delivered to this Future cannot be withdrawn a second time.
struct Registration<'a> {
    slot: &'a Mutex<Slot>,
    id: u64,
}
impl Drop for Registration<'_> {
    fn drop(&mut self) {
        let mut slot = self.slot.lock().unwrap();
        if let Some((_, None)) = slot.pending.remove(&self.id) {
            slot.outgoing.push((self.id, None));
        }
    }
}

#[derive(Default)]
struct Ready(AtomicBool);
impl Wake for Ready {
    fn wake(self: Arc<Self>) {
        self.0.store(true, Ordering::Release);
    }
}
#[derive(Clone)]
pub struct Context {
    quote_scope: u32,
    slot: Arc<Mutex<Slot>>,
    pub symbol: String,
    pub rules: Vec<u8>,
}
impl Context {
    /// Separate the decision quote from other concurrent branches (slots 0..4096).
    /// Reuse a slot only when the previous branch no longer needs its snapshot.
    pub fn branch(&self, quote_scope: u32) -> Self {
        Self {
            quote_scope,
            ..self.clone()
        }
    }
    pub fn event(&self) -> Event {
        self.slot.lock().unwrap().event
    }
    pub fn now(&self) -> f64 {
        self.event().now
    }
    pub async fn request(&self, mut r: Request) -> Result<Event> {
        let id = {
            let mut slot = self.slot.lock().unwrap();
            slot.serial += 1;
            let id = slot.serial;
            r.request_id = id;
            r.quote_scope = self.quote_scope;
            slot.outgoing.push((id, Some(r)));
            id
        };
        let _registration = Registration {
            slot: &self.slot,
            id,
        };
        let e = poll_fn(|cx| {
            let mut slot = self.slot.lock().unwrap();
            let (waker, result) = slot
                .pending
                .entry(id)
                .or_insert_with(|| (cx.waker().clone(), None));
            if let Some(e) = result {
                Poll::Ready(*e)
            } else {
                waker.clone_from(cx.waker());
                Poll::Pending
            }
        })
        .await;
        if e.code[0] == 0 {
            Ok(e)
        } else {
            Err(Error {
                code: text(&e.code).into(),
                message: text(&e.message).into(),
                blocked: e.blocked != 0,
                retry_after: (e.retry_after >= 0.).then_some(e.retry_after),
            })
        }
    }
    pub async fn next_quote(&self, deadline: f64) -> Result<Option<Event>> {
        let e = self
            .request(Request {
                op: WAIT_QUOTE,
                deadline,
                ..Default::default()
            })
            .await?;
        if text(&e.status) == "timeout" {
            Ok(None)
        } else {
            Ok(Some(e))
        }
    }
    pub async fn next_trade(&self, deadline: f64) -> Result<Option<Event>> {
        let e = self
            .request(Request {
                op: TRADE,
                deadline,
                ..Default::default()
            })
            .await?;
        Ok((text(&e.status) != "timeout").then_some(e))
    }
    pub async fn sleep(&self, seconds: f64) -> Result<Event> {
        self.until(self.now() + seconds).await
    }
    pub async fn quote(&self) -> Result<Event> {
        self.request(Request {
            op: QUOTE,
            ..Default::default()
        })
        .await
    }
    pub async fn progress(&self) -> Result<Event> {
        self.request(Request {
            op: PROGRESS,
            ..Default::default()
        })
        .await
    }
    pub async fn order(&self, handle: u64) -> Result<Event> {
        self.request(Request {
            op: ORDER,
            handle,
            ..Default::default()
        })
        .await
    }
    pub async fn until(&self, deadline: f64) -> Result<Event> {
        self.request(Request {
            op: TIMER,
            deadline,
            ..Default::default()
        })
        .await
    }
    pub async fn wait(&self, handle: u64, deadline: f64, or_quote: bool) -> Result<Event> {
        self.request(Request {
            op: WAIT_ORDER,
            handle,
            deadline,
            or_quote: or_quote.into(),
            ..Default::default()
        })
        .await
    }
    pub async fn submit(
        &self,
        price: Option<f64>,
        quantity: Option<f64>,
        deadline: f64,
    ) -> Result<u64> {
        self.request(Request {
            op: if price.is_some() { LIMIT } else { MARKET },
            price: price.unwrap_or_default(),
            quantity: quantity.unwrap_or_default(),
            deadline,
            ..Default::default()
        })
        .await
        .map(|e| e.handle)
    }
    pub async fn cancel(&self, handle: u64, deadline: f64, replace: bool) -> Result<Event> {
        self.request(Request {
            op: if replace { PREPARE_REPLACE } else { CANCEL },
            handle,
            deadline,
            ..Default::default()
        })
        .await
    }
    pub async fn replace(&self, handle: u64, price: Option<f64>, deadline: f64) -> Result<Event> {
        self.request(Request {
            op: REPLACE,
            handle,
            market: price.is_none().into(),
            price: price.unwrap_or_default(),
            deadline,
            ..Default::default()
        })
        .await
    }
    pub async fn trace(&self, message: &str) -> Result<()> {
        let mut r = Request {
            op: TRACE,
            ..Default::default()
        };
        put(&mut r.message, message);
        self.request(r).await.map(drop)
    }
}

pub trait Algorithm: Sized + Send + 'static {
    const ID: &'static str;
    const VERSION: &'static str;
    fn parse(params: &[u8]) -> Option<Self>;
    fn run(self, ctx: Context) -> impl Future<Output = Result<()>> + Send + 'static;
}

struct Task {
    slot: Arc<Mutex<Slot>>,
    future: Option<Pin<Box<dyn Future<Output = Result<()>> + Send>>>,
}
unsafe extern "C" fn validate<A: Algorithm>(params: Bytes) -> i32 {
    catch_unwind(|| {
        if A::parse(params.read()).is_some() {
            0
        } else {
            INVALID
        }
    })
    .unwrap_or(FAILED)
}
unsafe extern "C" fn create<A: Algorithm>(
    params: Bytes,
    symbol: Bytes,
    rules: Bytes,
) -> *mut c_void {
    catch_unwind(|| {
        let Some(algo) = A::parse(params.read()) else {
            return std::ptr::null_mut();
        };
        let slot = Arc::new(Mutex::new(Slot {
            event: Event::default(),
            serial: 0,
            pending: HashMap::new(),
            outgoing: Vec::new(),
        }));
        let ctx = Context {
            quote_scope: 0,
            slot: slot.clone(),
            symbol: String::from_utf8_lossy(symbol.read()).into_owned(),
            rules: rules.read().to_vec(),
        };
        Box::into_raw(Box::new(Task {
            slot,
            future: Some(Box::pin(algo.run(ctx))),
        }))
        .cast()
    })
    .unwrap_or(std::ptr::null_mut())
}
unsafe extern "C" fn step(ptr: *mut c_void, h: *const Host, token: u64, e: *const Event) -> i32 {
    catch_unwind(AssertUnwindSafe(|| {
        let t = &mut *ptr.cast::<Task>();
        if (*h).abi != ABI
            || (*h).size < std::mem::size_of::<Host>() as u32
            || (*e).size < std::mem::size_of::<Event>() as u32
        {
            return INVALID;
        }
        let (Some(submit), Some(withdraw)) = ((*h).submit, (*h).withdraw) else {
            return INVALID;
        };
        let wake = {
            let mut slot = t.slot.lock().unwrap();
            slot.event = *e;
            if (*e).op == START {
                None
            } else {
                let Some((waker, reply)) = slot.pending.get_mut(&(*e).request_id) else {
                    return STALE;
                };
                *reply = Some(*e);
                Some(waker.clone())
            }
        };
        if let Some(w) = wake {
            w.wake();
        }
        let Some(f) = &mut t.future else { return STALE };
        let ready = Arc::new(Ready::default());
        let waker = Waker::from(ready.clone());
        let mut cx = std::task::Context::from_waker(&waker);
        // Some combinators wake their parent while polling. Drain those wakes
        // before returning control to the host without running an executor.
        for _ in 0..4096 {
            match f.as_mut().poll(&mut cx) {
                Poll::Pending if ready.0.swap(false, Ordering::AcqRel) => continue,
                Poll::Pending => {
                    let actions = std::mem::take(&mut t.slot.lock().unwrap().outgoing);
                    for (id, r) in actions {
                        let rc = match r {
                            Some(r) => submit(token, &r),
                            None => withdraw(token, id),
                        };
                        if rc != 0 {
                            return rc;
                        }
                    }
                    return 0;
                }
                Poll::Ready(result) => {
                    t.future = None;
                    let mut r = Request {
                        op: FINISH,
                        ..Default::default()
                    };
                    if let Err(err) = result {
                        put(&mut r.code, &err.code);
                        put(&mut r.message, &err.message);
                        r.blocked = err.blocked.into();
                    }
                    // FINISH also drops all still outstanding host requests.
                    r.request_id = t.slot.lock().unwrap().serial + 1;
                    return submit(token, &r);
                }
            }
        }
        FAILED
    }))
    .unwrap_or(FAILED)
}
unsafe extern "C" fn stop(ptr: *mut c_void) {
    let _ = catch_unwind(|| (*ptr.cast::<Task>()).future = None);
}
unsafe extern "C" fn destroy(ptr: *mut c_void) {
    let _ = catch_unwind(|| drop(Box::from_raw(ptr.cast::<Task>())));
}
/// # Safety
/// The host supplies a writable table with the declared capacity.
pub unsafe fn init<A: Algorithm>(table: *mut Plugin) -> i32 {
    if table.is_null()
        || (*table).abi != ABI
        || (*table).size < std::mem::size_of::<Plugin>() as u32
    {
        return INVALID;
    }
    *table = Plugin {
        abi: ABI,
        size: std::mem::size_of::<Plugin>() as u32,
        id: Bytes::new(A::ID.as_bytes()),
        version: Bytes::new(A::VERSION.as_bytes()),
        validate: Some(validate::<A>),
        create: Some(create::<A>),
        on_event: Some(step),
        stop: Some(stop),
        destroy: Some(destroy),
    };
    0
}
#[macro_export]
macro_rules! export_plugin {
    ($ty:ty) => {
        /// # Safety
        /// Called by a v1 host with a writable plugin table.
        #[no_mangle]
        pub unsafe extern "C" fn axile_plugin_init(out: *mut $crate::abi::Plugin) -> i32 {
            unsafe { $crate::init::<$ty>(out) }
        }
    };
}
