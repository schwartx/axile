//! Concurrent futures polled exclusively by Axile's clock and execution notices.
pub mod resident;
use abi::*;
pub use axile_plugin_sys as abi;
pub use futures_util::{join, select_biased, try_join, FutureExt};
use serde_json::Value;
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
// Destructors can run while a cancelled response is removed under the slot
// lock. Keep releases on a separate queue and never retain host pointers.
type Releases = Arc<Mutex<Vec<u64>>>;
struct Lease {
    id: u64,
    releases: Releases,
}
impl Drop for Lease {
    fn drop(&mut self) {
        self.releases.lock().unwrap().push(self.id);
    }
}

/// An immutable decision snapshot. Clones share a single host reference.
/// Pass ownership to submit_at / replace_at, cloning first for another branch.
#[derive(Clone)]
pub struct Quote(Arc<Response>);
impl std::ops::Deref for Quote {
    type Target = Event;
    fn deref(&self) -> &Event {
        &self.0.event
    }
}
impl Quote {
    /// Full depth and metadata requested by snapshot or next_frame.
    pub fn data(&self) -> &Value {
        &self.0.data
    }
}
pub struct Response {
    pub event: Event,
    pub data: Value,
    lease: Option<Lease>,
}
impl Response {
    pub fn into_quote(self) -> Result<Quote> {
        if self.lease.is_none() {
            return Err(Error::blocked(
                "COMMON.MARKET_DATA.UNAVAILABLE",
                "缺少决策行情",
            ));
        }
        Ok(Quote(Arc::new(self)))
    }
}
struct Slot {
    identity: Value,
    event: Event,
    serial: u64,
    pending: HashMap<u64, (Waker, Option<Response>)>,
    outgoing: Vec<(u64, Option<(Request, Vec<u8>)>)>,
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
    slot: Arc<Mutex<Slot>>,
    releases: Releases,
    pub symbol: String,
    pub rules: Vec<u8>,
}
impl Context {
    pub fn identity(&self) -> Value {
        self.slot.lock().unwrap().identity.clone()
    }
    pub fn event(&self) -> Event {
        self.slot.lock().unwrap().event
    }
    pub fn now(&self) -> f64 {
        self.event().now
    }
    pub async fn request(&self, r: Request) -> Result<Event> {
        if matches!(r.op, QUOTE | WAIT_QUOTE) {
            return Err(Error::blocked(
                "COMMON.EXECUTION.ERROR",
                "行情请求请使用 quote、next_quote 或 exchange",
            ));
        }
        Ok(self.exchange(r, None).await?.event)
    }
    pub async fn exchange(&self, mut r: Request, input: Option<&Value>) -> Result<Response> {
        if !r.valid_input() || input.is_some() && !matches!(r.op, TIMER | MEMORY | TRACE) {
            return Err(Error::blocked(
                "COMMON.ORDER.INVALID",
                "无效请求，显式数量和限价必须为正数",
            ));
        }
        let data = match input {
            Some(v) if v.is_object() && v.get("plugin").is_none() => v.to_string().into_bytes(),
            Some(_) => {
                return Err(Error::blocked(
                    "COMMON.EXECUTION.ERROR",
                    "需要 JSON 对象且不能覆盖 plugin",
                ))
            }
            None => vec![],
        };
        if data.len() > 1_048_576 {
            return Err(Error::blocked("COMMON.EXECUTION.ERROR", "JSON 超过 1 MiB"));
        }

        let id = {
            let mut slot = self.slot.lock().unwrap();
            slot.serial += 1;
            let id = slot.serial;
            r.request_id = id;

            slot.outgoing.push((id, Some((r, data))));
            id
        };
        let _registration = Registration {
            slot: &self.slot,
            id,
        };
        let response = poll_fn(|cx| {
            let mut slot = self.slot.lock().unwrap();
            let (waker, result) = slot
                .pending
                .entry(id)
                .or_insert_with(|| (cx.waker().clone(), None));
            if let Some(e) = result.take() {
                slot.pending.remove(&id);
                Poll::Ready(e)
            } else {
                waker.clone_from(cx.waker());
                Poll::Pending
            }
        })
        .await;
        let e = response.event;
        if e.code[0] == 0 {
            Ok(response)
        } else {
            Err(Error {
                code: text(&e.code).into(),
                message: text(&e.message).into(),
                blocked: e.blocked != 0,
                retry_after: (e.retry_after >= 0.).then_some(e.retry_after),
            })
        }
    }
    pub async fn snapshot(&self) -> Result<Quote> {
        self.exchange(
            Request {
                op: QUOTE,
                details: 1,
                ..Default::default()
            },
            None,
        )
        .await?
        .into_quote()
    }
    pub async fn open_stream(&self) -> Result<u64> {
        Ok(self
            .request(Request {
                op: STREAM_OPEN,
                ..Default::default()
            })
            .await?
            .stream)
    }
    pub async fn close_stream(&self, stream: u64) -> Result<()> {
        self.request(Request {
            op: STREAM_CLOSE,
            stream,
            ..Default::default()
        })
        .await
        .map(drop)
    }
    pub async fn next_frame(
        &self,
        stream: u64,
        deadline: impl Into<Option<f64>>,
    ) -> Result<Option<Quote>> {
        let r = self
            .exchange(
                Request {
                    op: WAIT_QUOTE,
                    stream,
                    details: 1,
                    ..Request::until(deadline)
                },
                None,
            )
            .await?;
        if text(&r.event.status) == "timeout" {
            Ok(None)
        } else {
            r.into_quote().map(Some)
        }
    }
    pub async fn next_market_trade(
        &self,
        deadline: impl Into<Option<f64>>,
    ) -> Result<Option<Event>> {
        let deadline = deadline.into();
        loop {
            let e = self
                .request(Request {
                    op: MARKET_TRADE,
                    ..Request::until(deadline)
                })
                .await?;
            match text(&e.status) {
                "retry" => continue,
                "timeout" => return Ok(None),
                _ => return Ok(Some(e)),
            }
        }
    }
    pub async fn market_volume(&self) -> Result<f64> {
        Ok(self
            .request(Request {
                op: VOLUME,
                ..Default::default()
            })
            .await?
            .volume)
    }
    pub async fn orders(&self) -> Result<Vec<u64>> {
        let response = self
            .exchange(
                Request {
                    op: ORDERS,
                    ..Default::default()
                },
                None,
            )
            .await?;
        serde_json::from_value(response.data)
            .map_err(|_| Error::blocked("COMMON.EXECUTION.ERROR", "无效委托列表"))
    }
    pub async fn order_snapshot(&self, handle: u64) -> Result<Response> {
        self.exchange(
            Request {
                op: ORDER,
                handle,
                details: 1,
                ..Default::default()
            },
            None,
        )
        .await
    }
    pub async fn trades(&self, handle: Option<u64>) -> Result<Value> {
        if handle == Some(0) {
            return Err(Error::blocked("COMMON.ORDER.INVALID", "无效委托句柄"));
        }
        Ok(self
            .exchange(
                Request {
                    op: TRADES,
                    handle: handle.unwrap_or_default(),
                    ..Default::default()
                },
                None,
            )
            .await?
            .data)
    }
    pub async fn next_fill(&self, deadline: impl Into<Option<f64>>) -> Result<Option<Response>> {
        let r = self
            .exchange(
                Request {
                    op: TRADE,
                    ..Request::until(deadline)
                },
                None,
            )
            .await?;
        Ok((text(&r.event.status) != "timeout").then_some(r))
    }
    pub async fn memory(&self) -> Result<Value> {
        Ok(self
            .exchange(
                Request {
                    op: MEMORY,
                    ..Default::default()
                },
                None,
            )
            .await?
            .data)
    }
    pub async fn set_memory(&self, state: &Value) -> Result<()> {
        self.exchange(
            Request {
                op: MEMORY,
                ..Default::default()
            },
            Some(state),
        )
        .await
        .map(drop)
    }
    pub async fn trace_fields(&self, message: &str, fields: &Value) -> Result<()> {
        let mut r = Request {
            op: TRACE,
            ..Default::default()
        };
        put(&mut r.message, message);
        self.exchange(r, Some(fields)).await.map(drop)
    }
    pub async fn next_quote(&self, deadline: impl Into<Option<f64>>) -> Result<Option<Quote>> {
        let r = self
            .exchange(
                Request {
                    op: WAIT_QUOTE,
                    ..Request::until(deadline)
                },
                None,
            )
            .await?;
        if text(&r.event.status) == "timeout" {
            Ok(None)
        } else {
            r.into_quote().map(Some)
        }
    }
    pub async fn next_trade(&self, deadline: impl Into<Option<f64>>) -> Result<Option<Event>> {
        let e = self
            .request(Request {
                op: TRADE,
                ..Request::until(deadline)
            })
            .await?;
        Ok((text(&e.status) != "timeout").then_some(e))
    }
    pub async fn sleep(&self, seconds: f64) -> Result<Event> {
        self.until(self.now() + seconds).await
    }
    pub async fn quote(&self) -> Result<Quote> {
        self.exchange(
            Request {
                op: QUOTE,
                ..Default::default()
            },
            None,
        )
        .await?
        .into_quote()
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
    async fn timer(&self, when: Value) -> Result<Event> {
        Ok(self
            .exchange(
                Request {
                    op: TIMER,
                    ..Default::default()
                },
                Some(&when),
            )
            .await?
            .event)
    }
    /// Wait for a Unix timestamp in microseconds on the account clock.
    pub async fn until_us(&self, due_us: i64) -> Result<Event> {
        self.timer(serde_json::json!({"due_us":due_us})).await
    }
    pub async fn sleep_trading(&self, minutes: u32) -> Result<Event> {
        self.timer(serde_json::json!({"minutes":minutes})).await
    }
    pub async fn until(&self, deadline: f64) -> Result<Event> {
        self.request(Request {
            op: TIMER,
            deadline,
            ..Default::default()
        })
        .await
    }
    pub async fn wait(
        &self,
        handle: u64,
        deadline: impl Into<Option<f64>>,
        or_quote: bool,
    ) -> Result<Event> {
        self.request(Request {
            op: WAIT_ORDER,
            handle,
            or_quote: or_quote.into(),
            ..Request::until(deadline)
        })
        .await
    }
    pub async fn submit(
        &self,
        price: Option<f64>,
        quantity: Option<f64>,
        deadline: impl Into<Option<f64>>,
    ) -> Result<u64> {
        self.submit_at(None, price, quantity, false, deadline).await
    }
    pub async fn submit_at(
        &self,
        quote: Option<Quote>,
        price: Option<f64>,
        quantity: Option<f64>,
        retain: bool,
        deadline: impl Into<Option<f64>>,
    ) -> Result<u64> {
        self.request(Request {
            quote_id: self.decision(quote)?,
            retain: retain.into(),
            has_quantity: quantity.is_some().into(),
            op: if price.is_some() { LIMIT } else { MARKET },
            price: price.unwrap_or_default(),
            quantity: quantity.unwrap_or_default(),
            ..Request::until(deadline)
        })
        .await
        .map(|e| e.handle)
    }
    pub async fn cancel(
        &self,
        handle: u64,
        deadline: impl Into<Option<f64>>,
        replace: bool,
    ) -> Result<Event> {
        self.request(Request {
            op: if replace { PREPARE_REPLACE } else { CANCEL },
            handle,
            ..Request::until(deadline)
        })
        .await
    }
    pub async fn replace(
        &self,
        handle: u64,
        price: Option<f64>,
        deadline: impl Into<Option<f64>>,
    ) -> Result<Event> {
        self.replace_at(handle, None, price, None, deadline).await
    }
    pub async fn replace_at(
        &self,
        handle: u64,
        quote: Option<Quote>,
        price: Option<f64>,
        quantity: Option<f64>,
        deadline: impl Into<Option<f64>>,
    ) -> Result<Event> {
        self.request(Request {
            quote_id: self.decision(quote)?,
            has_quantity: quantity.is_some().into(),
            quantity: quantity.unwrap_or_default(),
            op: REPLACE,
            handle,
            market: price.is_none().into(),
            price: price.unwrap_or_default(),
            ..Request::until(deadline)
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
    fn decision(&self, quote: Option<Quote>) -> Result<u64> {
        let Some(q) = quote else { return Ok(0) };
        let lease = q.0.lease.as_ref().expect("owned quote");
        if !Arc::ptr_eq(&lease.releases, &self.releases) {
            return Err(Error::blocked(
                "COMMON.MARKET_DATA.UNAVAILABLE",
                "行情不属于当前插件实例",
            ));
        }
        Ok(lease.id)
    }
}
pub trait Algorithm: Sized + Send + 'static {
    const ID: &'static str;
    const VERSION: &'static str;
    fn parse(params: &[u8]) -> Option<Self>;
    fn validate(params: &[u8]) -> std::result::Result<(), String> {
        Self::parse(params)
            .map(drop)
            .ok_or_else(|| "插件参数组合不合法".to_owned())
    }
    fn run(self, ctx: Context) -> impl Future<Output = Result<()>> + Send + 'static;
}

struct Task {
    releases: Releases,
    slot: Arc<Mutex<Slot>>,
    future: Option<Pin<Box<dyn Future<Output = Result<()>> + Send>>>,
}
unsafe extern "C" fn validate<A: Algorithm>(
    params: Bytes,
    error: *mut std::ffi::c_char,
    capacity: usize,
) -> i32 {
    catch_unwind(|| match A::validate(params.read()) {
        Ok(()) => 0,
        Err(message) => {
            if !error.is_null() && capacity > 0 {
                put(std::slice::from_raw_parts_mut(error, capacity), &message);
            }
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
            identity: Value::Null,
            event: Event::default(),
            serial: 0,
            pending: HashMap::new(),
            outgoing: Vec::new(),
        }));
        let releases = Releases::default();
        let ctx = Context {
            releases: releases.clone(),
            slot: slot.clone(),
            symbol: String::from_utf8_lossy(symbol.read()).into_owned(),
            rules: rules.read().to_vec(),
        };
        Box::into_raw(Box::new(Task {
            releases,
            slot,
            future: Some(Box::pin(algo.run(ctx))),
        }))
        .cast()
    })
    .unwrap_or(std::ptr::null_mut())
}
unsafe extern "C" fn step(
    ptr: *mut c_void,
    h: *const Host,
    token: u64,
    e: *const Event,
    json: Bytes,
) -> i32 {
    catch_unwind(AssertUnwindSafe(|| {
        let t = &mut *ptr.cast::<Task>();
        if (*h).abi != ABI
            || (*h).size < std::mem::size_of::<Host>() as u32
            || (*e).size < std::mem::size_of::<Event>() as u32
        {
            return INVALID;
        }
        let (Some(submit), Some(withdraw), Some(release)) =
            ((*h).submit, (*h).withdraw, (*h).quote_release)
        else {
            return INVALID;
        };
        // Submit first: a consumed Quote may already have queued its final
        // release during this poll. The host pins the decision inside submit.
        let flush_releases = || {
            let mut ids = t.releases.lock().unwrap();
            for id in ids.drain(..) {
                let rc = release(token, id);
                if rc != 0 {
                    return rc;
                }
            }
            0
        };
        let wake = {
            let mut slot = t.slot.lock().unwrap();
            slot.event = *e;
            let data = if json.len == 0 {
                Value::Null
            } else {
                let Ok(v) = serde_json::from_slice(json.read()) else {
                    return INVALID;
                };
                v
            };
            if (*e).op == START {
                slot.identity = data;
                None
            } else {
                let Some((waker, reply)) = slot.pending.get_mut(&(*e).request_id) else {
                    return STALE;
                };
                let lease = ((*e).quote_id != 0).then(|| Lease {
                    id: (*e).quote_id,
                    releases: t.releases.clone(),
                });
                *reply = Some(Response {
                    event: *e,
                    data,
                    lease,
                });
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
                            Some((r, data)) => submit(token, &r, Bytes::new(&data)),
                            None => withdraw(token, id),
                        };
                        if rc != 0 {
                            return rc;
                        }
                    }
                    return flush_releases();
                }
                Poll::Ready(result) => {
                    t.future = None;
                    let rc = flush_releases();
                    if rc != 0 {
                        return rc;
                    }
                    let mut r = Request {
                        op: FINISH,
                        ..Default::default()
                    };
                    if let Err(err) = result {
                        put(&mut r.code, &err.code);
                        put(&mut r.message, &err.message);
                        r.blocked = err.blocked.into();
                        if let Some(seconds) = err.retry_after {
                            r.has_retry_after = 1;
                            r.retry_after = seconds;
                        }
                    }
                    // FINISH also drops all still outstanding host requests.
                    r.request_id = t.slot.lock().unwrap().serial + 1;
                    return submit(token, &r, Bytes::new(&[]));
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
