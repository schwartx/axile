//! Owning side of the broker ABI. The library outlives all in-flight calls and
//! destroy joins foreign callback threads before the host context is released.
mod assets;
mod events;
mod operations;
mod probe;
pub(super) mod public;
mod rows;

use super::{
    clock::Clock,
    quota::{
        charge::{with_session, Charge},
        session::Session,
    },
    Account, Error, Result,
};
use crate::broker_registry::Entry;
use axile_accounting::activity::{OrderRow, TradeRow};
use axile_broker_abi::*;
use libloading::Library;
use serde_json::{json, Value};
use std::{
    ffi::c_void,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, Weak,
    },
};

type Ptr = *mut c_void;
use AxStr as S;

fn text(value: &S) -> Result<&str> {
    unsafe { value.text() }.map_err(Error::invalid)
}

fn decode(data: &S) -> Result<Value> {
    serde_json::from_str(text(data)?).map_err(|_| Error::invalid("交易接口返回的 JSON 无效"))
}

struct Host {
    account: Weak<Account>,
    clock: Arc<Clock>,
    active: AtomicBool,
    callbacks: AxHost,
    streams: crate::runtime::execution::Streams,
    progress: Mutex<Option<std::sync::mpsc::Sender<Value>>>,
}

pub(in crate::runtime) struct Broker {
    api: AxBrokerApi,
    handle: Ptr,
    host: Box<Host>,
    _library: Option<Library>,
}

// ABI v1 requires concurrent requests and synchronous, scoped AxCall replies.
unsafe impl Send for Broker {}
unsafe impl Sync for Broker {}

impl Drop for Broker {
    fn drop(&mut self) {
        self.deactivate();
        unsafe { (self.api.destroy.unwrap())(self.handle) }
    }
}

#[derive(Default)]
pub(in crate::runtime) struct Response {
    pub value: Value,
    pub orders: Vec<OrderRow>,
    pub trades: Vec<TradeRow>,
    trade_assets: Vec<String>,
    pub quotes: Vec<crate::runtime::price::PriceData>,
}

type Authorize<'a> = &'a mut (dyn FnMut(&str) -> Result<()> + Send);

struct Call<'a> {
    host: &'a Host,
    session: Option<&'a Session>,
    extra: Option<Charge>,
    authorize: Option<Authorize<'a>>,
    result: Response,
    error: Option<Error>,
}

impl<'a> Call<'a> {
    fn new(host: &'a Host, session: Option<&'a Session>, authorize: Option<Authorize<'a>>) -> Self {
        Self {
            host,
            session,
            authorize,
            extra: None,
            result: Response::default(),
            error: None,
        }
    }
    fn callbacks(&mut self) -> AxCall {
        AxCall {
            ctx: std::ptr::from_mut(self).cast(),
            meter: Some(meter),
            authorize: Some(authorize),
            receipt: Some(receipt),
            result: Some(result),
            error: Some(error),
            orders: Some(orders),
            trades: Some(trades),
            quotes: Some(quotes),
        }
    }
    fn finish(mut self, code: i32) -> Result<Response> {
        if self.error.is_none() && (code != 0 || self.authorize.is_some()) {
            self.error = Some(Error::unavailable("交易接口未完成请求或未确认发送许可"));
        }
        if let Some(extra) = self.extra.take() {
            extra.finish(self.error.as_ref(), None)?;
        }
        match self.error {
            Some(e) => Err(e),
            None => Ok(self.result),
        }
    }
}

unsafe fn accept(ctx: Ptr, f: impl FnOnce(&mut Call<'_>) -> Result<()>) -> i32 {
    let call = &mut *ctx.cast::<Call<'_>>();
    if call.error.is_some() {
        return -1;
    }
    call.error = f(call).err();
    if call.error.is_none() {
        0
    } else {
        -1
    }
}
unsafe extern "C" fn meter(ctx: Ptr, op: S, symbol: S) -> i32 {
    accept(ctx, |call| {
        if let Some(extra) = call.extra.take() {
            extra.finish(None, None)?;
        }
        let session = call
            .session
            .ok_or_else(|| Error::invalid("交易接口缺少额度会话"))?;
        let symbol = text(&symbol)?;
        call.extra = Some(Charge::acquire(
            session,
            text(&op)?,
            (!symbol.is_empty()).then_some(symbol),
            None,
            None,
            &Value::Null,
        )?);
        Ok(())
    })
}
unsafe extern "C" fn authorize(ctx: Ptr, id: S) -> i32 {
    accept(ctx, |call| {
        if !call.host.active.load(Ordering::Acquire) {
            return Err(Error::unavailable("交易接口已关闭"));
        }
        let confirm = call
            .authorize
            .take()
            .ok_or_else(|| Error::invalid("缺少发送许可或重复发送"))?;
        confirm(text(&id)?)
    })
}
unsafe extern "C" fn receipt(ctx: Ptr, item: *const AxOrder) {
    orders(ctx, item, 1);
}
unsafe fn slice<'a, T>(p: *const T, n: usize) -> Result<&'a [T]> {
    if n == 0 {
        return Ok(&[]);
    }
    if p.is_null() || n > isize::MAX as usize / size_of::<T>() {
        return Err(Error::invalid("交易接口返回的数组无效"));
    }
    Ok(std::slice::from_raw_parts(p, n))
}
unsafe extern "C" fn orders(ctx: Ptr, items: *const AxOrder, n: usize) {
    accept(ctx, |call| {
        for r in slice(items, n)? {
            call.result.orders.push(rows::order(r, &call.host.clock)?);
        }
        Ok(())
    });
}
unsafe extern "C" fn trades(ctx: Ptr, items: *const AxTrade, n: usize) {
    accept(ctx, |call| {
        for r in slice(items, n)? {
            call.result.trades.push(rows::trade(r, &call.host.clock)?);
            call.result
                .trade_assets
                .push(text(&r.quote_asset)?.to_owned());
        }
        Ok(())
    });
}
unsafe extern "C" fn quotes(ctx: Ptr, items: *const AxQuote, n: usize) {
    accept(ctx, |call| {
        for r in slice(items, n)? {
            call.result.quotes.push(rows::quote(r, &call.host.clock)?);
        }
        Ok(())
    });
}
unsafe extern "C" fn result(ctx: Ptr, data: S) {
    accept(ctx, |call| {
        call.result.value = decode(&data)?;
        Ok(())
    });
}
unsafe extern "C" fn error(ctx: Ptr, data: S) {
    accept(ctx, |_| {
        let details = decode(&data)?;
        let mut e = Error::unavailable(details["message"].as_str().unwrap_or("交易接口请求失败"));
        if let Some(fields) = details.as_object() {
            e.details.as_object_mut().unwrap().extend(fields.clone());
        }
        Err(e)
    });
}

impl Broker {
    pub fn open(
        entry: &Entry,
        config: &Value,
        account: Weak<Account>,
        clock: Arc<Clock>,
    ) -> Result<Self> {
        let (init, library) = entry.load()?;
        let api = unsafe {
            let p = init();
            if p.is_null()
                || (*p).abi_version != AX_BROKER_ABI
                || ((*p).struct_size as usize) < size_of::<AxBrokerApi>()
            {
                return Err(Error::invalid("交易接口 ABI 版本或函数表长度不匹配"));
            }
            *p
        };
        if api.create.is_none()
            || api.destroy.is_none()
            || api.request.is_none()
            || api.send_order.is_none()
            || api.send_cancel.is_none()
        {
            return Err(Error::invalid("交易接口函数表不完整"));
        }
        let mut host = Box::new(Host {
            account,
            clock,
            active: AtomicBool::new(true),
            callbacks: AxHost::default(),
            streams: Default::default(),
            progress: Mutex::default(),
        });
        host.callbacks = events::callbacks(std::ptr::from_mut(&mut *host).cast());
        let mut call = Call::new(&host, None, None);
        let handle = unsafe {
            api.create.unwrap()(
                &host.callbacks,
                S::borrow(&config.to_string()),
                &call.callbacks(),
            )
        };
        if handle.is_null() {
            return Err(call
                .error
                .unwrap_or_else(|| Error::unavailable("交易接口初始化失败")));
        }
        Ok(Self {
            api,
            handle,
            host,
            _library: library,
        })
    }
    pub fn streams(&self) -> &crate::runtime::execution::Streams {
        &self.host.streams
    }
    pub fn deactivate(&self) {
        self.host.active.store(false, Ordering::Release);
    }
    pub fn account(&self) -> Result<Arc<Account>> {
        self.host
            .account
            .upgrade()
            .ok_or_else(|| Error::unavailable("账户已关闭"))
    }
    pub fn request(&self, name: &str, args: &Value, session: Option<&Session>) -> Result<Response> {
        let mut call = Call::new(&self.host, session, None);
        let code = unsafe {
            self.api.request.unwrap()(
                self.handle,
                S::borrow(name),
                S::borrow(&args.to_string()),
                &call.callbacks(),
            )
        };
        call.finish(code)
    }
    pub fn query(&self, name: &str, args: Value) -> Result<Response> {
        let account = self.account()?;
        with_session(&account, name == "instruments", |s| {
            self.request(name, &args, Some(s))
        })
    }
    pub fn state(&self) -> Result<Value> {
        self.request("state", &Value::Null, None).map(|r| r.value)
    }
    pub fn step(&self, name: &str, status: &str, details: &Value) -> Result<()> {
        self.host.step(name, status, details)
    }
    pub fn send(
        &self,
        session: &Session,
        request: &AxOrderRequest,
        confirm: Authorize<'_>,
    ) -> Result<OrderRow> {
        let mut call = Call::new(&self.host, Some(session), Some(confirm));
        let code = unsafe { self.api.send_order.unwrap()(self.handle, request, &call.callbacks()) };
        let mut result = call.finish(code)?;
        result
            .orders
            .pop()
            .filter(|_| result.orders.is_empty())
            .ok_or_else(|| Error::unavailable("柜台未返回唯一委托回执，等待核对"))
    }
    fn cancel(
        &self,
        session: &Session,
        request: &AxCancelRequest,
        confirm: Authorize<'_>,
    ) -> Result<Response> {
        let mut call = Call::new(&self.host, Some(session), Some(confirm));
        let code =
            unsafe { self.api.send_cancel.unwrap()(self.handle, request, &call.callbacks()) };
        call.finish(code)
    }
}

impl Account {
    pub(super) fn broker(&self) -> Result<Arc<Broker>> {
        self.broker
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| Error::unavailable("交易账户未连接"))
    }

    pub(super) fn broker_revision(&self) -> Result<Option<(u64, bool)>> {
        let broker = self.broker.lock().unwrap().clone();
        broker
            .map(|b| {
                let state = b.state()?;
                Ok((
                    state["revision"]
                        .as_u64()
                        .ok_or_else(|| Error::invalid("连接版本缺失"))?,
                    state["recovering"] == true,
                ))
            })
            .transpose()
    }

    pub(super) fn market_status(&self) -> Result<Option<String>> {
        let broker = self.broker.lock().unwrap().clone();
        broker
            .map(|b| Ok(b.state()?["market_status"].as_str().map(String::from)))
            .transpose()
            .map(Option::flatten)
    }

    pub(super) fn open_broker(&self) -> Result<()> {
        let config = {
            let current = self.config.lock().unwrap();
            json!({"broker_type":self.broker_type,"account_config":current["account_config"],"account_id":self.account_id,"market":current["market"]})
        };
        let session = Broker::open(
            &self.broker_entry,
            &config,
            self.owner.clone(),
            self.clock.clone(),
        )?;
        *self.broker.lock().unwrap() = Some(Arc::new(session));
        Ok(())
    }

    pub(super) fn close_broker(&self) {
        let broker = self.broker.lock().unwrap().take();
        if let Some(b) = broker {
            b.deactivate();
        }
        self.instrument_epoch.lock().unwrap().clear();
        *self.quotes.lock().unwrap() = Default::default();
    }
}
