//! Single-flight futures polled exclusively by Axile's clock and execution notices.
use abi::*;
pub use axile_plugin_sys as abi;
use std::{
    ffi::c_void,
    future::{poll_fn, Future},
    panic::{catch_unwind, AssertUnwindSafe},
    pin::Pin,
    sync::{Arc, Mutex},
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
    request: Option<Request>,
}
pub struct Context {
    slot: Arc<Mutex<Slot>>,
    pub symbol: String,
    pub rules: Vec<u8>,
}
impl Context {
    pub fn event(&self) -> Event {
        self.slot.lock().unwrap().event
    }
    pub fn now(&self) -> f64 {
        self.event().now
    }
    /// The mutable borrow prevents concurrent requests on the same instance.
    pub async fn request(&mut self, r: Request) -> Result<Event> {
        let mut first = true;
        poll_fn(|_| {
            let mut slot = self.slot.lock().unwrap();
            if first {
                first = false;
                slot.request = Some(r);
                return Poll::Pending;
            }
            let e = slot.event;
            Poll::Ready(if e.code[0] == 0 {
                Ok(e)
            } else {
                Err(Error {
                    code: text(&e.code).into(),
                    message: text(&e.message).into(),
                    blocked: e.blocked != 0,
                    retry_after: (e.retry_after >= 0.).then_some(e.retry_after),
                })
            })
        })
        .await
    }
    pub async fn quote(&mut self) -> Result<Event> {
        self.request(Request {
            op: QUOTE,
            ..Default::default()
        })
        .await
    }
    pub async fn progress(&mut self) -> Result<Event> {
        self.request(Request {
            op: PROGRESS,
            ..Default::default()
        })
        .await
    }
    pub async fn order(&mut self, handle: u64) -> Result<Event> {
        self.request(Request {
            op: ORDER,
            handle,
            ..Default::default()
        })
        .await
    }
    pub async fn until(&mut self, deadline: f64) -> Result<Event> {
        self.request(Request {
            op: TIMER,
            deadline,
            ..Default::default()
        })
        .await
    }
    pub async fn wait(&mut self, handle: u64, deadline: f64, or_quote: bool) -> Result<Event> {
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
        &mut self,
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
    pub async fn cancel(&mut self, handle: u64, deadline: f64, replace: bool) -> Result<Event> {
        self.request(Request {
            op: if replace { PREPARE_REPLACE } else { CANCEL },
            handle,
            deadline,
            ..Default::default()
        })
        .await
    }
    pub async fn replace(
        &mut self,
        handle: u64,
        price: Option<f64>,
        deadline: f64,
    ) -> Result<Event> {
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
    pub async fn trace(&mut self, message: &str) -> Result<()> {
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
            request: None,
        }));
        let ctx = Context {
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
        t.slot.lock().unwrap().event = *e;
        let Some(f) = &mut t.future else { return STALE };
        let r = match f
            .as_mut()
            .poll(&mut std::task::Context::from_waker(Waker::noop()))
        {
            Poll::Pending => match t.slot.lock().unwrap().request.take() {
                Some(r) => r,
                None => return INVALID,
            },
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
                r
            }
        };
        let Some(submit) = (*h).request else {
            return INVALID;
        };
        submit(token, &r)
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
