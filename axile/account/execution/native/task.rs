//! Identical request dispatch in the account and the replay workbench.
//! Only the owner can select the ledger, leg, time and quote evidence.
use super::{abi::*, failure, order, progress, receipt, Action, Instance, Plan};
use crate::runtime::{price::PriceData, Error, Result};
use axile_accounting::engine::{Failure, Intent, OrderView, PositionView, Watch};
use std::{
    collections::{BTreeMap, VecDeque},
    sync::Arc,
};

pub trait Execution {
    fn now(&self) -> f64;
    fn position(&self) -> Result<PositionView>;
    fn order(&self, handle: u64) -> Result<OrderView>;
    fn quote(&mut self) -> Result<PriceData>;
    fn send(&mut self, intent: Intent, deadline: f64, quote: Option<PriceData>) -> Result<u64>;
    fn withdraw(&mut self, ticket: u64);
    fn watch(&mut self, r: &Request) -> Result<Watch>;
}

pub struct Task {
    instance: Instance,
    event: Event,
    ready: VecDeque<Event>,
    pending: BTreeMap<u64, Event>, // driver ticket -> response envelope
    evidence: BTreeMap<u32, PriceData>,
}
pub enum Yield {
    Pending,
    Finished(Option<Failure>),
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
        Ok(Self {
            instance: Instance::new(plan, symbol, rules)?,
            ready: VecDeque::from([event]),
            pending: BTreeMap::new(),
            event,
            evidence: BTreeMap::new(),
        })
    }
    pub fn tickets(&self) -> impl Iterator<Item = u64> + '_ {
        self.pending.keys().copied()
    }
    pub fn complete(&mut self, n: &axile_accounting::engine::Notice) -> Result<()> {
        let Some(mut event) = self.pending.remove(&n.ticket) else {
            return Err(Error::invalid("插件票据失效"));
        };
        receipt(&mut event, n.status, n.handle, n.trade.as_ref());
        if let Some(f) = &n.error {
            failure(&mut event, f);
        }
        self.ready.push_back(event);
        Ok(())
    }
    pub fn stop(&mut self, host: &mut impl Execution) {
        for ticket in self.tickets() {
            host.withdraw(ticket);
        }
        self.pending.clear();
        self.ready.clear();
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
        } else {
            self.ready.retain(|e| e.request_id != id);
        }
    }
    pub fn drive(&mut self, host: &mut impl Execution) -> Result<Yield> {
        let result = self.drain(host);
        if !matches!(result, Ok(Yield::Pending)) {
            self.stop(host);
        }
        result
    }
    fn drain(&mut self, host: &mut impl Execution) -> Result<Yield> {
        let mut budget = 4096usize;
        while let Some(mut event) = self.ready.pop_front() {
            event.now = host.now();
            if event.op == WAIT_QUOTE && text(&event.status) == "ready" && event.code[0] == 0 {
                self.evidence.remove(&event.quote_scope);
                match host.quote() {
                    Ok(q) => {
                        snapshot(&mut event, &q);
                        self.evidence.insert(event.quote_scope, q);
                    }
                    Err(err) if err.interrupts_execution() => return Err(err),
                    Err(err) => failure(&mut event, &Failure::from(&err)),
                }
            }
            let actions = self.instance.step(&event)?;
            budget = budget
                .checked_sub(actions.len())
                .ok_or_else(|| Error::invalid("插件连续同步请求超限"))?;
            for action in actions {
                match action {
                    Action::Withdraw(id) => self.withdraw(host, id),
                    Action::Submit(r) => {
                        if r.op == FINISH {
                            self.instance.finished = true;
                            return Ok(Yield::Finished((r.code[0] != 0).then(|| Failure {
                                code: text(&r.code).into(),
                                message: text(&r.message).into(),
                                blocked: r.blocked != 0,
                                retry_after: None,
                            })));
                        }
                        self.issue(host, &r)?;
                    }
                }
            }
        }
        if self.pending.is_empty() {
            return Err(Error::invalid("插件没有挂起请求且未结束"));
        }
        Ok(Yield::Pending)
    }
    fn issue(&mut self, host: &mut impl Execution, r: &Request) -> Result<()> {
        if matches!(r.op, LIMIT | MARKET | PREPARE_REPLACE | CANCEL | REPLACE) {
            let (op, handle, quantity, price, deadline) =
                (r.op, r.handle, r.quantity, r.price, r.deadline);
            // @trace 原生算法提交交易请求或退出
            trace!(op, handle, quantity, price, deadline);
        }
        let e = self.event;
        self.event = Event {
            op: r.op,
            ticket: r.request_id,
            request_id: r.request_id,
            quote_scope: r.quote_scope,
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
        match self.dispatch(host, r) {
            Ok(Some(ticket)) => {
                self.pending.insert(ticket, self.event);
                return Ok(());
            }
            Ok(None) => (),
            Err(err) if err.interrupts_execution() => return Err(err),
            Err(err) => failure(&mut self.event, &Failure::from(&err)),
        }
        self.ready.push_back(self.event);
        Ok(())
    }
    fn dispatch(&mut self, host: &mut impl Execution, r: &Request) -> Result<Option<u64>> {
        let e = &mut self.event;
        match r.op {
            TRACE => {
                let message = text(&r.message);
                // @trace 原生算法主动记录
                trace!(message);
            }
            PROGRESS => progress(e, host.position()?),
            ORDER => order(e, &host.order(r.handle)?),
            QUOTE => {
                self.evidence.remove(&r.quote_scope);
                let q = host.quote()?;
                snapshot(e, &q);
                self.evidence.insert(r.quote_scope, q);
            }
            LIMIT | MARKET | REPLACE => {
                let quote = match self.evidence.remove(&r.quote_scope) {
                    Some(q) => q,
                    None => host.quote()?,
                };
                let market = r.op == MARKET || r.op == REPLACE && r.market != 0;
                let order = (
                    (r.quantity > 0.).then_some(r.quantity),
                    if market { quote.row.1 } else { r.price },
                    market,
                    false,
                );
                let intent = if r.op == REPLACE {
                    Intent::Replace(r.handle, order)
                } else {
                    Intent::Submit(order)
                };
                return host.send(intent, r.deadline, Some(quote)).map(Some);
            }
            CANCEL | PREPARE_REPLACE => {
                self.evidence.remove(&r.quote_scope);
                let intent = if r.op == CANCEL {
                    Intent::Cancel(r.handle)
                } else {
                    Intent::PrepareReplace(r.handle)
                };
                return host.send(intent, r.deadline, None).map(Some);
            }
            WAIT_ORDER | WAIT_QUOTE | TRADE | TIMER => match host.watch(r)? {
                Watch::Ready(status, t) => receipt(e, status, 0, t.as_deref()),
                Watch::Pending(ticket) => return Ok(Some(ticket)),
            },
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
        _ => Condition::Until,
    }
}

fn snapshot(e: &mut Event, q: &PriceData) {
    e.bid = q.row.2.first().map_or(0., |v| v.0);
    e.ask = q.row.3.first().map_or(0., |v| v.0);
    e.last = q.row.1;
    e.book_valid = q.book_valid().into();
}
