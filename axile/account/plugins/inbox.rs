use super::*;
use crate::runtime::execution::{
    driver::ExecutionLeg,
    market::Volume,
    native::algorithm::{Algorithm, Response},
};
use axile_accounting::engine::TradingEvent;
use std::collections::{HashMap, VecDeque};

type MarketTrade = (i64, f64, f64, bool);

// 逐帧输入等到对应的等待请求胜出才消费。取消请求不会吃掉下一帧。
#[derive(Default)]
pub struct Inputs {
    pub(super) turn: Option<oneshot::Sender<Result<Yield>>>,
    unread: bool,
    serial: u64,
    streams: HashMap<u64, usize>,
    frames: VecDeque<Arc<PriceData>>,
    pub(in crate::runtime) ticks: Option<VecDeque<MarketTrade>>,
    pub(in crate::runtime) volume: Volume,
    pub(in crate::runtime) decisions: HashMap<u64, Arc<PriceData>>,
}

impl Leg {
    // watch 和推送都先锁任务再锁 Driver。查询快照只更新累计量。
    pub(in crate::runtime) fn market_quote(&self, q: &PriceData, pushed: Option<&Arc<PriceData>>) {
        let mut inbox = self.inbox.lock().unwrap();
        inbox.volume.observe(q, pushed.is_some());
        let Some(frame) = pushed else { return };
        let mut ready = !inbox.unread;
        inbox.unread = true;
        if !inbox.streams.is_empty() {
            inbox.frames.push_back(frame.clone());
            for unread in inbox.streams.values_mut() {
                ready |= *unread == 0;
                *unread += 1;
            }
        }
        if ready {
            self.notify_market(&inbox, TradingEvent::Quote);
        }
    }

    pub(in crate::runtime) fn market_tick(&self, trade: MarketTrade) {
        let mut inbox = self.inbox.lock().unwrap();
        if let Volume::Trades(total) = &mut inbox.volume {
            *total += trade.2;
        }
        let Some(ticks) = &mut inbox.ticks else {
            return;
        };
        ticks.push_back(trade);
        if ticks.len() == 1 {
            self.notify_market(&inbox, TradingEvent::MarketTrade);
        }
    }

    fn notify_market(&self, inbox: &Inbox<ExecutionLeg>, event: TradingEvent) {
        if self.api.notify(&mut self.run.engine.driver(), event) && inbox.plugin.is_some() {
            self.run.control.wake.notify_one();
        }
    }
}

impl Inputs {
    pub(in crate::runtime) fn latest(&mut self, leg: &Leg) -> Option<PriceData> {
        self.unread = false;
        leg.run.engine.quotes.get(leg.symbol())
    }
    pub(in crate::runtime) fn open_stream(&mut self) -> u64 {
        self.serial += 1;
        self.streams.insert(self.serial, 0);
        self.serial
    }
    pub(in crate::runtime) fn close_stream(&mut self, id: u64) {
        self.streams.remove(&id);
        self.trim_frames();
    }
    fn trim_frames(&mut self) {
        let keep = self.streams.values().copied().max().unwrap_or(0);
        self.frames.drain(..self.frames.len() - keep);
    }
    pub(in crate::runtime) fn pop_quote(&mut self, id: u64) -> Option<PriceData> {
        let unread = self.streams.get_mut(&id)?;
        let index = self.frames.len() - *unread;
        let frame = self.frames.get(index)?.clone();
        *unread -= 1;
        if index == 0 {
            self.trim_frames();
        }
        Some(Arc::unwrap_or_clone(frame))
    }
    pub(in crate::runtime) fn quote_ready(&self, stream: u64) -> bool {
        if stream == 0 {
            self.unread
        } else {
            self.streams.get(&stream).is_some_and(|&n| n > 0)
        }
    }
}

impl Inbox<ExecutionLeg> {
    pub fn start((algorithm, initial): (Algorithm, Response)) -> Self {
        let mut inbox = Self::new(Default::default(), Some(Box::new(algorithm)));
        inbox.queue.push_back(initial);
        inbox
    }
    pub fn stop(self, host: &mut impl crate::runtime::execution::native::algorithm::Execution) {
        if let Some(mut p) = self.plugin {
            p.stop(host);
        }
    }
}

pub struct Inbox<H: Host> {
    pub(in crate::runtime) plugin: Option<Box<H::Plugin>>,
    pub(in crate::runtime) queue: VecDeque<H::Input>,
    pub(in crate::runtime) state: H::State,
}

impl<H: Host> Inbox<H> {
    pub(in crate::runtime) fn new(state: H::State, plugin: Option<Box<H::Plugin>>) -> Self {
        Self {
            state,
            plugin,
            queue: VecDeque::new(),
        }
    }
}

impl<H: Host> std::ops::Deref for Inbox<H> {
    type Target = H::State;
    fn deref(&self) -> &H::State {
        &self.state
    }
}
impl<H: Host> std::ops::DerefMut for Inbox<H> {
    fn deref_mut(&mut self) -> &mut H::State {
        &mut self.state
    }
}
