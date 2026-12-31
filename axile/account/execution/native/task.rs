//! Identical request dispatch in the account and the replay workbench.
//! Only the owner can select the ledger, leg, time and quote evidence.
use super::{abi::*, failure, order, progress, receipt, Instance, Plan};
use crate::runtime::{price::PriceData, Error, Result};
use axile_accounting::engine::{Failure, Intent, OrderView, PositionView, Watch};
use std::sync::Arc;

pub trait Execution {
    fn now(&self) -> f64;
    fn position(&self) -> Result<PositionView>;
    fn order(&self, handle: u64) -> Result<OrderView>;
    fn quote(&mut self) -> Result<PriceData>;
    fn send(&mut self, intent: Intent, deadline: f64, quote: Option<PriceData>) -> Result<u64>;
    fn watch(&mut self, r: &Request) -> Result<Watch>;
}

pub struct Task {
    instance: Instance,
    pub event: Event,
    evidence: Option<PriceData>,
}
pub enum Yield {
    Pending(u64),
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
            event,
            evidence: None,
        })
    }
    pub fn drive(&mut self, host: &mut impl Execution) -> Result<Yield> {
        // Bound synchronous work even for a misbehaving plugin requesting only snapshots.
        for _ in 0..4096 {
            self.event.now = host.now();
            let (ticket, r) = self.instance.step(&self.event)?;
            if matches!(
                r.op,
                LIMIT | MARKET | PREPARE_REPLACE | CANCEL | REPLACE | FINISH
            ) {
                let (op, handle, quantity, price, deadline) =
                    (r.op, r.handle, r.quantity, r.price, r.deadline);
                // @trace 原生算法提交交易请求或退出
                trace!(op, handle, quantity, price, deadline);
            }
            let e = self.event;
            self.event = Event {
                op: r.op,
                ticket,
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
            match self.dispatch(host, &r) {
                Ok(Some(y)) => return Ok(y),
                Ok(None) => (),
                Err(err) if err.interrupts_execution() => return Err(err),
                Err(err) => failure(&mut self.event, &Failure::from(&err)),
            }
        }
        Err(Error::invalid("插件连续同步请求超限"))
    }
    fn dispatch(&mut self, host: &mut impl Execution, r: &Request) -> Result<Option<Yield>> {
        let e = &mut self.event;
        match r.op {
            FINISH => {
                return Ok(Some(Yield::Finished((r.code[0] != 0).then(|| Failure {
                    code: text(&r.code).into(),
                    message: text(&r.message).into(),
                    blocked: r.blocked != 0,
                    retry_after: None,
                }))))
            }
            TRACE => {
                let message = text(&r.message);
                // @trace 原生算法主动记录
                trace!(message);
            }
            PROGRESS => progress(e, host.position()?),
            ORDER => order(e, &host.order(r.handle)?),
            QUOTE => {
                self.evidence = None;
                let q = host.quote()?;
                e.bid = q.row.2.first().map_or(0., |v| v.0);
                e.ask = q.row.3.first().map_or(0., |v| v.0);
                e.last = q.row.1;
                e.book_valid = q.book_valid().into();
                self.evidence = Some(q);
            }
            LIMIT | MARKET | REPLACE => {
                let quote = match self.evidence.take() {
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
                return host
                    .send(intent, r.deadline, Some(quote))
                    .map(Yield::Pending)
                    .map(Some);
            }
            CANCEL | PREPARE_REPLACE => {
                self.evidence = None;
                let intent = if r.op == CANCEL {
                    Intent::Cancel(r.handle)
                } else {
                    Intent::PrepareReplace(r.handle)
                };
                return host
                    .send(intent, r.deadline, None)
                    .map(Yield::Pending)
                    .map(Some);
            }
            WAIT_ORDER | WAIT_QUOTE | TRADE | TIMER => match host.watch(r)? {
                Watch::Ready(status, t) => receipt(e, status, 0, t.as_deref()),
                Watch::Pending(ticket) => return Ok(Some(Yield::Pending(ticket))),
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
