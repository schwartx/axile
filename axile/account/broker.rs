//! Owning side of the broker ABI. The library outlives all in-flight calls and
//! destroy joins foreign callback threads before the host context is released.
mod assets;
mod events;
mod operations;
mod probe;
mod submission;
mod subscription;
pub(super) use submission::{Placement, SendFailure, SendResult};
pub(super) use subscription::Subscriptions;
mod validation;
pub use validation::run_validation_worker;
pub mod public;
mod rows;

use super::{
    clock::Clock,
    quota::{
        charge::{with_session, Charge, Meter},
        session::Session,
    },
    Account, Error, Result,
};
use crate::broker_registry::{Installation, Plugin};
use axile_accounting::activity::{OrderRow, TradeRow};
use axile_accounting::execution::SubmissionReceipt;
use axile_broker_abi::*;
use serde_json::{json, Value};
use std::{
    ffi::c_void,
    sync::{Arc, Mutex, RwLock, Weak},
};

type Ptr = *mut c_void;
use AxStr as S;

fn text(value: &S) -> Result<&str> {
    unsafe { value.text() }.map_err(Error::invalid)
}

fn decode(data: &S) -> Result<Value> {
    serde_json::from_str(text(data)?).map_err(|_| Error::invalid("交易接口返回的 JSON 无效"))
}

pub enum QuoteUse {
    Planning,
    Snapshot,
    Execution,
    Valuation,
}

#[derive(Clone, Copy)]
enum QuoteSource {
    Push,
    Query,
}

pub(super) struct Host {
    // 断开连接取得写锁，等在途回报入账后再清除账本。
    account: RwLock<Weak<Account>>,
    simulation: Option<Arc<Broker>>,
    forward: Weak<Broker>,
    trace_linked: bool,
    clock: Arc<Clock>,
    callbacks: AxHost,
    trade_maker: AxTradeMakerV1,
    pub(super) quotes: crate::runtime::quotes::Quotes,
    pub(super) streams: crate::runtime::execution::Streams,
    progress: Mutex<Option<std::sync::mpsc::Sender<Value>>>,
    pub(super) read_only_orders: Mutex<ReadOnlyOrders>,
}

/// 只能在交易接口原端管理的委托。仅合并到在途视图，不进入策略清理或成交账本。
#[derive(Default, serde::Deserialize)]
pub(super) struct ReadOnlyOrders {
    pub rows: Vec<crate::pb::LiveOrder>,
    pub error: Option<String>,
    #[serde(skip)]
    pub revision: u64,
}

impl Host {
    pub(super) fn trace_account(&self) -> Option<i64> {
        Some(self.account.try_read().ok()?.upgrade()?.account_id)
    }
}

#[derive(serde::Deserialize, serde::Serialize)]
pub(super) struct BrokerState {
    pub connected: bool,
    pub revision: u64,
    pub recovering: bool,
    pub market_status: Option<String>,
    pub account_mark: String,
    pub split_positions: bool,
    pub parameter_model: String,
}

impl BrokerState {
    pub(super) fn market_available(&self) -> bool {
        !matches!(
            self.market_status.as_deref(),
            Some("disconnected" | "error" | "recovering")
        )
    }
}

pub struct Broker {
    api: AxBrokerApi,
    handle: Ptr,
    pub(super) host: Box<Host>,
    market: Mutex<Option<subscription::Subscription>>,
    opening_rates: Mutex<std::collections::HashMap<String, (u64, String, crate::pb::Rates)>>,
}

// ABI v1 requires concurrent requests and synchronous, scoped AxCall replies.
unsafe impl Send for Broker {}
unsafe impl Sync for Broker {}

impl Drop for Broker {
    fn drop(&mut self) {
        unsafe { (self.api.destroy.unwrap())(self.handle) }
    }
}

struct Fill {
    row: TradeRow,
    unit: Option<f64>,
}

#[derive(Default)]
pub struct Response {
    pub value: Value,
    pub orders: Vec<OrderRow>,
    ack: Option<Box<SubmissionReceipt>>,
    trades: Option<Vec<Fill>>,
    pub quotes: Vec<crate::runtime::price::PriceData>,
}

type Authorize<'a> = &'a mut (dyn FnMut(&str) -> Result<()> + Send);

struct Call<'a> {
    host: &'a Host,
    meter: Option<Meter<'a>>,
    extra: Option<Charge>,
    authorize: Option<Authorize<'a>>,
    result: Response,
    error: Option<Error>,
}

impl<'a> Call<'a> {
    fn new(host: &'a Host, meter: Option<Meter<'a>>, authorize: Option<Authorize<'a>>) -> Self {
        super::trace::Operation::check_broker(host.trace_linked);
        Self {
            host,
            meter,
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
            ack: Some(ack),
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
        let meter = call
            .meter
            .as_ref()
            .ok_or_else(|| Error::invalid("交易接口缺少额度会话"))?;
        let symbol = text(&symbol)?;
        let request = meter.acquire(
            text(&op)?,
            (!symbol.is_empty()).then_some(symbol),
            None,
            None,
        );
        call.extra = Some(request.map_err(|mut error| {
            if let Some(block) = &mut error.quota_block {
                block.nested = true;
            }
            error
        })?);
        Ok(())
    })
}
unsafe extern "C" fn authorize(ctx: Ptr, id: S) -> i32 {
    accept(ctx, |call| {
        if call.host.account.read().unwrap().upgrade().is_none() {
            return Err(Error::unavailable("交易接口已关闭"));
        }
        let confirm = call
            .authorize
            .take()
            .ok_or_else(|| Error::invalid("缺少发送许可或重复发送"))?;
        confirm(text(&id)?)
    })
}
unsafe extern "C" fn ack(ctx: Ptr, item: *const AxOrderIdentity) {
    accept(ctx, |call| {
        let id = item
            .as_ref()
            .ok_or_else(|| Error::invalid("缺少委托身份"))?;
        if call.result.ack.is_some() {
            return Err(Error::invalid("重复提交回执"));
        }
        call.result.ack = Some(Box::new(SubmissionReceipt {
            key: (text(&id.symbol)?.into(), text(&id.order_id)?.into()),
            info: axile_accounting::activity::OrderInfo {
                client_order_id: text(&id.client_order_id)?.into(),
                exchange_order_id: text(&id.exchange_order_id)?.into(),
                native_symbol: text(&id.native_symbol)?.into(),
                trading_day: text(&id.trading_day)?.into(),
                native_identity: rows::identity(&id.identity)?,
                ..Default::default()
            },
            snapshot: None,
        }));
        Ok(())
    });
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
        let fills = call.result.trades.get_or_insert_default();
        for r in slice(items, n)? {
            fills.push(rows::trade(r, call.host.trade_maker)?);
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
        let message = details["message"].as_str().unwrap_or("交易接口请求失败");
        let mut e = if details["timed_out"] == true {
            Error::new(tonic::Code::DeadlineExceeded, message)
        } else {
            Error::unavailable(message)
        };
        if let Some(fields) = details.as_object() {
            e.details.as_object_mut().unwrap().extend(fields.clone());
        }
        Err(e)
    });
}

impl Broker {
    pub(crate) fn open(
        entry: &Installation,
        config: &Value,
        account: Weak<Account>,
        clock: Arc<Clock>,
    ) -> Result<Self> {
        let (api, trace_linked) = entry.load()?;
        let mut host = Box::new(Host {
            simulation: None,
            forward: Weak::new(),
            trace_linked,
            account: RwLock::new(account),
            clock,
            callbacks: AxHost::default(),
            trade_maker: entry.trade_maker(),
            quotes: Default::default(),
            streams: Default::default(),
            progress: Mutex::default(),
            read_only_orders: Mutex::default(),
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
            market: Mutex::default(),
            opening_rates: Mutex::default(),
        })
    }
    pub fn account(&self) -> Result<Arc<Account>> {
        self.host
            .account
            .read()
            .unwrap()
            .upgrade()
            .ok_or_else(|| Error::unavailable("账户已关闭"))
    }
    pub fn request<'a>(
        &'a self,
        name: &'static str,
        args: &Value,
        session: Option<&'a Session>,
        confirm: Option<Authorize<'a>>,
    ) -> Result<Response> {
        use super::trace::Operation;
        let mut call = Call::new(&self.host, session.map(Meter::new), confirm);
        let invoke = || {
            let code = unsafe {
                self.api.request.unwrap()(
                    self.handle,
                    S::borrow(name),
                    S::borrow(&args.to_string()),
                    &call.callbacks(),
                )
            };
            (code, call.finish(code))
        };
        // Polling and unsolicited callbacks do not create business operations.
        if name == "state" {
            return invoke().1;
        }
        let Some(parent) = Operation::current() else {
            return invoke().1;
        };
        // Each query has its own Context under the same external operation.
        parent.request(|| {
            // @trace $柜台操作
            trace!(name);
            let (code, result) = invoke();
            let error = result.as_ref().err();
            let broker = error.and_then(|e| e.details["error_id"].as_i64());
            trace!(status = error.map(|e| e.code), code, broker);
            result
        })
    }
    pub fn query(&self, name: &'static str, args: Value) -> Result<Response> {
        let account = self.account()?;
        with_session(&account, name == "instruments", |s| {
            self.request(name, &args, Some(s), None)
        })
    }
    pub fn query_json<T: serde::de::DeserializeOwned>(
        &self,
        name: &'static str,
        args: Value,
    ) -> Result<T> {
        Ok(serde_json::from_value(self.query(name, args)?.value)?)
    }
    pub(super) fn state(&self) -> Result<BrokerState> {
        Ok(serde_json::from_value(
            self.request("state", &Value::Null, None, None)?.value,
        )?)
    }
    fn send(
        &self,
        session: &Session,
        request: &AxOrderRequest,
        confirm: Authorize<'_>,
    ) -> Result<SubmissionReceipt> {
        let mut call = Call::new(&self.host, Some(Meter::new(session)), Some(confirm));
        let code = unsafe { self.api.send_order.unwrap()(self.handle, request, &call.callbacks()) };
        let mut result = call.finish(code)?;
        match (result.ack, result.orders.pop()) {
            (Some(ack), None) => Ok(*ack),
            (None, Some(row)) if result.orders.is_empty() => Ok(row.into()),
            _ => Err(Error::unavailable("柜台未返回唯一委托回执，等待核对")),
        }
    }
    fn cancel(
        &self,
        session: &Session,
        request: &AxCancelRequest,
        confirm: Authorize<'_>,
    ) -> Result<Option<OrderRow>> {
        let mut call = Call::new(&self.host, Some(Meter::new(session)), Some(confirm));
        let code =
            unsafe { self.api.send_cancel.unwrap()(self.handle, request, &call.callbacks()) };
        let mut response = call.finish(code)?;
        if response.ack.is_some() || response.orders.len() > 1 {
            return Err(Error::invalid("柜台撤单回执无效"));
        }
        Ok(response.orders.pop())
    }
}

impl Account {
    pub(super) fn simulation_stream(&self) -> Option<Arc<Broker>> {
        self.simulation_market
            .lock()
            .unwrap()
            .as_ref()
            .map(|(stream, _)| stream.clone())
    }

    pub(super) fn maintain_simulation(&self) -> Result<()> {
        let enabled = {
            let cfg = self.config.lock().unwrap();
            if cfg["account_config"]["quote_source"]["kind"] != "broker" {
                return Ok(());
            }
            cfg["is_started"] == true || self.conditional.has_active()
        };
        if !enabled {
            if let Some(stream) = self.simulation_stream() {
                if self
                    .mark_pending
                    .swap(false, std::sync::atomic::Ordering::AcqRel)
                {
                    self.broker()?
                        .request("checkpoint", &Value::Null, None, None)?;
                }
                stream.request("signal_hold", &json!([]), None, None)?;
            }
            return Ok(());
        }
        if self.simulation_stream().is_none() {
            self.load_simulation()?;
        }
        if self
            .mark_pending
            .swap(false, std::sync::atomic::Ordering::AcqRel)
        {
            let broker = self.broker()?;
            let held = broker.request("held", &Value::Null, None, None)?.value;
            let stream = self
                .simulation_stream()
                .ok_or_else(|| Error::unavailable("模拟行情会话未启动"))?;
            stream.request("signal_hold", &held, None, None)?;
            if held.as_array().is_some_and(|s| !s.is_empty()) {
                broker.value_simulation().inspect_err(|_| {
                    self.mark_pending
                        .store(true, std::sync::atomic::Ordering::Release)
                })?;
            }
        }
        Ok(())
    }

    pub fn broker(&self) -> Result<Arc<Broker>> {
        self.broker
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| Error::unavailable("交易账户未连接"))
    }

    pub(super) fn broker_state(&self) -> Result<Option<BrokerState>> {
        let broker = self.broker.lock().unwrap().clone();
        broker.map(|b| b.state()).transpose()
    }

    pub(super) fn load_simulation(&self) -> Result<()> {
        let _guard = self.resources.lock().unwrap();
        if self.broker.lock().unwrap().is_none() {
            self.open_broker(false)?;
            self.replay_connection(true);
        }
        Ok(())
    }

    pub(super) fn open_broker(&self, login: bool) -> Result<Arc<Broker>> {
        let config = {
            let current = self.config.lock().unwrap();
            json!({"broker_type":self.plugin.id(),"account_config":current["account_config"],"account_id":self.account_id,"market":current["market"],
                "supports_read_only_orders":true})
        };
        let session = Broker::open(
            self.plugin.installation,
            &config,
            self.owner.clone(),
            self.clock.clone(),
        )?;
        // 连接完成前不对外提供实例，避免合约查询与登录交错。
        if self.plugin.manifest["signal"] != true {
            session.query("connect", json!({"login":login}))?;
        }
        let broker = Arc::new(session);
        if self.plugin.manifest["signal"] == true
            && config["account_config"]["quote_source"]["kind"] == "broker"
        {
            let (plugin, market) =
                super::signal::signal_market(&config["account_config"]["quote_source"])?;
            let (mut stream, session) = Broker::standalone(&plugin, &market, true)?;
            stream.host.simulation = Some(broker.clone());
            stream.request("market_connect", &json!({"stream":true}), None, None)?;
            *self.simulation_market.lock().unwrap() = Some((Arc::new(stream), session));
            self.mark_pending
                .store(true, std::sync::atomic::Ordering::Release);
        }
        if self.clock.virtual_time() {
            if let Some(advance) = self.plugin.installation.clock_advance() {
                // 重连替换旧回调。仅在调用期间保持句柄有效，避免时钟与柜台循环引用。
                let current = Arc::downgrade(&broker);
                self.clock.set_advance_hook(Some(Arc::new(move |now_ms| {
                    if let Some(broker) = current.upgrade() {
                        unsafe { advance(broker.handle, now_ms) }
                    }
                })));
            }
        }
        *self.broker.lock().unwrap() = Some(broker.clone());
        Ok(broker)
    }

    pub(super) fn close_broker(&self) -> Result<()> {
        self.clock.set_advance_hook(None);
        let market = self.simulation_market.lock().unwrap().take();
        let streaming = market.is_some();
        drop(market);
        let broker = self.broker.lock().unwrap().take();
        if let Some(b) = broker {
            let saved = if streaming {
                b.request("checkpoint", &Value::Null, None, None).map(drop)
            } else {
                Ok(())
            };
            b.market.lock().unwrap().take();
            *b.host.account.write().unwrap() = Weak::new();
            saved?;
        }
        Ok(())
    }
}
