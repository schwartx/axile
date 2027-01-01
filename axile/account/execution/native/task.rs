//! Identical request dispatch in the account and the replay workbench.
//! Only the owner can select the ledger, leg, time and quote evidence.
use super::{abi::*, failure, order, progress, receipt, Action, Instance, Plan};
use crate::runtime::{price::PriceData, Error, Result};
use axile_accounting::activity::TradeRow;
use axile_accounting::engine::{Failure, Intent, OrderView, PositionView, Watch};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, HashSet, VecDeque},
    sync::Arc,
};

pub trait Execution {
    fn now(&self) -> f64;
    fn timer_deadline(&self, when: crate::runtime::timing::When) -> Result<f64>;
    fn position(&self) -> Result<PositionView>;
    fn order(&self, handle: u64) -> Result<OrderView>;
    fn orders(&self) -> Result<Vec<u64>>;
    fn trades(&self, h: Option<u64>) -> Result<Vec<TradeRow>>;
    fn open_stream(&mut self) -> Result<u64>;
    fn close_stream(&mut self, id: u64) -> Result<()>;
    fn pop_quote(&mut self, id: u64) -> Result<PriceData>;
    fn market_trade(&mut self) -> Result<Option<(i64, f64, f64, bool)>> {
        Err(Error::unsupported("当前交易接口不提供市场逐笔成交"))
    }
    fn volume(&mut self) -> Result<f64>;
    fn quote(&mut self) -> Result<PriceData>;
    fn send(
        &mut self,
        intent: Intent,
        deadline: Option<f64>,
        quote: Option<PriceData>,
    ) -> Result<u64>;
    fn withdraw(&mut self, ticket: u64);
    fn watch(&mut self, r: &Request) -> Result<Watch>;
}

// A queued quote has no plugin owner yet. Withdrawing the response drops it
// directly, including when a sibling Future wins in the same batch.
enum Payload {
    Data(Value),
    Quote(Box<PriceData>),
}
pub struct Task {
    instance: Instance,
    event: Event,
    ready: VecDeque<(Event, Payload)>,
    pending: BTreeMap<u64, Event>, // driver ticket -> response envelope
    streams: HashSet<u64>,
    pub memory: Value,
}
pub enum Yield {
    Pending,
    Finished(Option<Failure>),
}
// 一次只消费一个输入。同步产生的新输入继续交付，直到挂起、结束或失败。
pub(in crate::runtime) fn run_ready(
    mut step: impl FnMut() -> Result<Option<Yield>>,
) -> Result<Yield> {
    use std::panic::{catch_unwind, AssertUnwindSafe};
    catch_unwind(AssertUnwindSafe(|| loop {
        if let Some(outcome) = step()? {
            return Ok(outcome);
        }
    }))
    .unwrap_or_else(|_| Err(Error::internal("插件异常退出")))
}

impl Task {
    pub fn start(
        plan: Arc<Plan>,
        symbol: &str,
        rules: &[u8],
        tick: f64,
        setup: PositionView,
    ) -> Result<Self> {
        let mut event = Event {
            tick,
            ..Default::default()
        };
        progress(&mut event, setup);
        let plan_info = plan.identity.clone();
        Ok(Self {
            instance: Instance::new(plan, symbol, rules)?,
            ready: VecDeque::from([(event, Payload::Data(plan_info))]),
            pending: BTreeMap::new(),
            event,
            streams: HashSet::new(),
            memory: json!({}),
        })
    }
    pub(super) fn attach(
        &mut self,
        leg: &crate::runtime::execution::driver::Leg,
        direct: bool,
    ) -> Result<()> {
        self.instance.register(leg.run.control.wake.clone());
        if let Some((_, Payload::Data(meta))) = self.ready.front_mut() {
            meta["direct"] = json!(direct);
            meta["leg"] = json!(leg.command.leg);
            meta["stock_session"] = json!(leg
                .run
                .inputs
                .stock_session
                .map(|(phase, day)| (phase, day.to_string())));
            if self.instance.plan.adapter {
                meta["runtime"] = json!(leg.run.broker.account()?.instance);
            }
        }
        Ok(())
    }
    pub(in crate::runtime) fn ready(&mut self) -> bool {
        if self
            .instance
            .wake
            .as_ref()
            .is_some_and(|w| w.1.pending.swap(false, std::sync::atomic::Ordering::AcqRel))
        {
            self.ready.push_back((
                Event {
                    op: WAKE,
                    ..Default::default()
                },
                Payload::Data(Value::Null),
            ));
        }
        !self.ready.is_empty()
    }
    pub fn tickets(&self) -> impl Iterator<Item = u64> + '_ {
        self.pending.keys().copied()
    }
    pub fn complete(&mut self, n: &axile_accounting::engine::Notice) -> Result<()> {
        self.accept(n)
            .then_some(())
            .ok_or_else(|| Error::invalid("插件票据失效"))
    }
    pub(in crate::runtime) fn accept(&mut self, n: &axile_accounting::engine::Notice) -> bool {
        let Some(mut event) = self.pending.remove(&n.ticket) else {
            return false;
        };
        receipt(&mut event, n.status, n.handle, n.trade.as_ref());
        if let Some(f) = &n.error {
            failure(&mut event, f);
        }
        self.ready.push_back((
            event,
            Payload::Data(n.trade.as_ref().map_or(Value::Null, trade)),
        ));
        true
    }
    pub fn stop(&mut self, host: &mut impl Execution) {
        self.instance.wake.take();
        for ticket in self.tickets() {
            host.withdraw(ticket);
        }
        for id in self.streams.drain() {
            let _ = host.close_stream(id);
        }
        self.pending.clear();
        self.ready.clear();
        self.instance.quotes.clear();
    }
    fn withdraw(&mut self, host: &mut impl Execution, id: u64) {
        let ticket = self
            .pending
            .iter()
            .find(|(_, e)| e.request_id == id)
            .map(|(&t, _)| t);
        if let Some(ticket) = ticket {
            self.pending.remove(&ticket);
            host.withdraw(ticket);
        } else if let Some(index) = self.ready.iter().position(|(e, _)| e.request_id == id) {
            let (event, _) = self.ready.remove(index).unwrap();
            if event.op == STREAM_OPEN && self.streams.remove(&event.stream) {
                let _ = host.close_stream(event.stream);
            }
        }
    }
    pub fn drive(&mut self, host: &mut impl Execution) -> Result<Yield> {
        let result = self.drain(host, None);
        if !matches!(result, Ok(Yield::Pending)) {
            self.stop(host);
        }
        result
    }
    pub(in crate::runtime) fn drain(
        &mut self,
        host: &mut impl Execution,
        deadline: Option<(&crate::runtime::clock::Clock, i64)>,
    ) -> Result<Yield> {
        let mut budget = 4096usize;
        run_ready(|| {
            let Some((mut event, payload)) = self.ready.pop_front() else {
                if self.pending.is_empty() && !self.instance.armed {
                    return Err(Error::invalid("插件没有挂起请求且未结束"));
                }
                return Ok(Some(Yield::Pending));
            };
            let mut data = match payload {
                Payload::Data(v) => v,
                Payload::Quote(q) => self.snapshot(&mut event, *q),
            };
            event.more = (!self.ready.is_empty()).into();
            event.now = host.now();
            if event.code[0] == 0 && text(&event.status) == "ready" {
                if let Err(err) = self.read_ready(host, &mut event, &mut data) {
                    if err.interrupts_execution() {
                        return Err(err);
                    }
                    failure(&mut event, &Failure::from(&err));
                }
            }
            let bytes = if data.is_null() {
                Vec::new()
            } else {
                serde_json::to_vec(&data)?
            };
            let actions = self.instance.step(&event, &bytes, deadline)?;
            budget = budget
                .checked_sub(actions.len())
                .ok_or_else(|| Error::invalid("插件连续同步请求超限"))?;
            for action in actions {
                match action {
                    Action::Withdraw(id) => self.withdraw(host, id),
                    Action::Submit(mut r, input, quote) => {
                        if r.op == FINISH {
                            self.instance.finished = true;
                            return Ok(Some(Yield::Finished((r.code[0] != 0).then(|| Failure {
                                code: text(&r.code).into(),
                                message: text(&r.message).into(),
                                blocked: r.blocked != 0,
                                retry_after: (r.has_retry_after != 0).then_some(r.retry_after),
                            }))));
                        }
                        self.issue(host, &mut r, input, quote)?;
                    }
                }
            }
            Ok(None)
        })
    }
    fn read_ready(
        &mut self,
        host: &mut impl Execution,
        e: &mut Event,
        data: &mut Value,
    ) -> Result<()> {
        match e.op {
            WAIT_QUOTE => {
                let q = if e.stream == 0 {
                    host.quote()?
                } else {
                    host.pop_quote(e.stream)?
                };
                *data = self.snapshot(e, q);
            }
            MARKET_TRADE => {
                if let Some((time, price, qty, buyer_maker)) = host.market_trade()? {
                    e.timestamp = time;
                    e.price = price;
                    e.quantity = qty;
                    e.buyer_maker = buyer_maker.into();
                } else {
                    put(&mut e.status, "retry");
                }
            }
            _ => (),
        }
        Ok(())
    }
    fn snapshot(&mut self, e: &mut Event, q: PriceData) -> Value {
        e.timestamp = q.timestamp;
        e.volume_known = q.volume_known.into();
        e.volume = q.row.4;
        e.volume_is_cumulative = q.volume_is_cumulative.into();
        snapshot(e, &q);
        let payload = if e.details != 0 {
            q.payload()
        } else {
            Value::Null
        };
        e.quote_id = self.instance.expose_quote(q);
        payload
    }
    fn issue(
        &mut self,
        host: &mut impl Execution,
        r: &mut Request,
        input: Value,
        quote: Option<Box<PriceData>>,
    ) -> Result<()> {
        if matches!(
            r.op,
            LIMIT | MARKET | DIRECT | PREPARE_REPLACE | CANCEL | REPLACE
        ) {
            let (op, handle, quantity, price, deadline) =
                (r.op, r.handle, r.quantity, r.price, r.deadline);
            // @trace 原生算法提交交易请求或退出
            trace!(op, handle, quantity, price, deadline);
        }
        let e = self.event;
        self.event = Event {
            op: r.op,
            request_id: r.request_id,
            stream: r.stream,
            details: r.details,
            handle: r.handle,
            start: e.start,
            tick: e.tick,
            buy: e.buy,
            closing: e.closing,
            clearing: e.clearing,
            initial: e.initial,
            target: e.target,
            retry_after: -1.,
            ..Default::default()
        };
        let mut data = Value::Null;
        let result = if r.op == QUOTE {
            match host.quote() {
                Ok(price) => {
                    self.ready
                        .push_back((self.event, Payload::Quote(Box::new(price))));
                    return Ok(());
                }
                Err(e) => Err(e),
            }
        } else {
            self.dispatch(host, r, input, quote, &mut data)
        };
        match result {
            Ok(Some(ticket)) => {
                self.pending.insert(ticket, self.event);
                return Ok(());
            }
            Ok(None) => (),
            Err(err) if err.interrupts_execution() => return Err(err),
            Err(err) => failure(&mut self.event, &Failure::from(&err)),
        }
        self.ready.push_back((self.event, Payload::Data(data)));
        Ok(())
    }
    fn dispatch(
        &mut self,
        host: &mut impl Execution,
        r: &mut Request,
        input: Value,
        quote: Option<Box<PriceData>>,
        data: &mut Value,
    ) -> Result<Option<u64>> {
        let e = &mut self.event;
        match r.op {
            CLOCK => (),
            EXERCISE if self.instance.plan.exercise => {
                let (action, qty, check, interval) =
                    serde_json::from_value(input["request"].clone())?;
                return host
                    .send(
                        Intent::Exercise(action, qty, check, interval),
                        r.deadline(),
                        None,
                    )
                    .map(Some);
            }
            TRACE => {
                let message = text(&r.message);
                let fields = input.to_string();
                // @trace 原生算法主动记录
                trace!(message, fields);
            }
            MEMORY => {
                if !input.is_null() {
                    self.memory = input;
                }
                *data = self.memory.clone();
            }
            ORDERS => *data = json!(host.orders()?),
            TRADES => {
                let handle = (r.handle != 0).then_some(r.handle);
                if let Some(h) = handle {
                    host.order(h)?;
                }
                *data = Value::Array(host.trades(handle)?.iter().map(trade).collect());
            }
            VOLUME => {
                e.volume = host.volume()?;
                e.volume_known = 1;
            }
            STREAM_OPEN => {
                e.stream = host.open_stream()?;
                self.streams.insert(e.stream);
            }
            STREAM_CLOSE => {
                if self
                    .pending
                    .values()
                    .chain(self.ready.iter().map(|(e, _)| e))
                    .any(|e| e.op == WAIT_QUOTE && e.stream == r.stream)
                {
                    return Err(Error::invalid("请先撤回该行情流的挂起请求"));
                }
                if !self.streams.remove(&r.stream) {
                    return Err(Error::invalid("行情流已失效"));
                }
                host.close_stream(r.stream)?;
            }
            PROGRESS => progress(e, host.position()?),
            ORDER => {
                let row = host.order(r.handle)?;
                if r.details != 0 {
                    *data = json!(row.0);
                }
                order(e, &row);
            }
            LIMIT | MARKET | DIRECT | REPLACE => {
                let quote = match quote {
                    Some(q) => *q,
                    None => host.quote()?,
                };
                let market = r.op == MARKET || matches!(r.op, REPLACE | DIRECT) && r.market != 0;
                if r.op == DIRECT {
                    use axile_accounting::engine::{OrderPrice, OrderRequest, OrderSide};
                    let side = match input["side"].as_str() {
                        Some("BUY_OPEN") => OrderSide::BuyOpen,
                        Some("BUY_CLOSE") => OrderSide::BuyClose,
                        Some("SELL_OPEN") => OrderSide::SellOpen,
                        Some("SELL_CLOSE") => OrderSide::SellClose,
                        _ => return Err(Error::invalid("自主委托必须指定买卖和开平")),
                    };
                    let price = if market {
                        OrderPrice::Market {
                            reference: quote.row.1,
                        }
                    } else {
                        OrderPrice::Limit(r.price)
                    };
                    let request = OrderRequest {
                        side,
                        quantity: r.quantity,
                        price,
                    };
                    return host
                        .send(Intent::Direct(request), r.deadline(), Some(quote))
                        .map(Some);
                }
                let order = (
                    (r.has_quantity != 0).then_some(r.quantity),
                    if market { quote.row.1 } else { r.price },
                    market,
                    r.retain != 0,
                );
                let intent = if r.op == REPLACE {
                    Intent::Replace(r.handle, order)
                } else {
                    Intent::Submit(order)
                };
                return host.send(intent, r.deadline(), Some(quote)).map(Some);
            }
            CANCEL | PREPARE_REPLACE => {
                let intent = if r.op == CANCEL {
                    Intent::Cancel(r.handle)
                } else {
                    Intent::PrepareReplace(r.handle)
                };
                return host.send(intent, r.deadline(), None).map(Some);
            }
            WAIT_ORDER | WAIT_QUOTE | TRADE | TIMER | MARKET_TRADE => {
                if r.op == WAIT_QUOTE && r.stream != 0 && !self.streams.contains(&r.stream) {
                    return Err(Error::invalid("行情流已失效"));
                }
                if r.op == MARKET_TRADE {
                    if let Some((time, price, qty, maker)) = host.market_trade()? {
                        e.timestamp = time;
                        e.price = price;
                        e.quantity = qty;
                        e.buyer_maker = maker.into();
                        put(&mut e.status, "consumed");
                        return Ok(None);
                    }
                }
                // Resolve calendar time once. Cancellation, wakeups and the leg
                // timeout still belong to the existing Driver watch.
                if r.op == TIMER && !input.is_null() {
                    if r.deadline != 0. {
                        return Err(Error::invalid("不能同时指定两种计时方式"));
                    }
                    r.deadline = host.timer_deadline(serde_json::from_value(input)?)?;
                }
                match host.watch(r)? {
                    Watch::Ready(status, t) => {
                        receipt(e, status, 0, t.as_deref());
                        if let Some(t) = t {
                            *data = trade(&t);
                        }
                    }
                    Watch::Pending(ticket) => return Ok(Some(ticket)),
                }
            }
            _ => return Err(Error::unsupported("插件请求不受支持")),
        }
        Ok(None)
    }
}
pub fn condition(r: &Request, unread: bool) -> axile_accounting::engine::Condition {
    use axile_accounting::engine::Condition;
    match r.op {
        WAIT_ORDER => Condition::Order(r.handle, (r.or_quote != 0).then_some(unread)),
        WAIT_QUOTE => Condition::Quote(unread),
        TRADE => Condition::Trade,
        MARKET_TRADE => Condition::Market(unread),
        _ => Condition::Until,
    }
}

fn snapshot(e: &mut Event, q: &PriceData) {
    e.bid = q.row.2.first().map_or(0., |v| v.0);
    e.ask = q.row.3.first().map_or(0., |v| v.0);
    e.last = q.row.1;
    e.book_valid = q.book_valid().into();
}

fn trade(t: &TradeRow) -> Value {
    let mut v = crate::runtime::ledger::snapshot::trade(t);
    if let Some(id) = &t.2.native_trade_id {
        v["trade_id"] = json!(id);
    }
    v
}
