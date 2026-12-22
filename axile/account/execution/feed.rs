//! 交易算法订阅的逐笔行情与决策快照。
use super::executor::Executor;
use crate::runtime::price::PyPrice;
use axile_accounting::engine::Intent;
#[cfg(feature = "python")]
use pyo3::exceptions::PyValueError;
#[cfg(feature = "python")]
use pyo3::prelude::*;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, Weak};
type MarketTrade = (i64, f64, f64, Option<bool>);

struct Subscription {
    feed: Arc<Mutex<Feed>>,
    engine: Weak<Executor>,
    wake: Arc<tokio::sync::Notify>,
}

#[derive(Default)]
pub(in crate::runtime) struct Streams(Mutex<HashMap<String, HashMap<u64, Subscription>>>);

impl Streams {
    pub(super) fn register(
        &self,
        run: &super::driver::Run,
        symbol: &str,
        id: u64,
        feed: Arc<Mutex<Feed>>,
    ) {
        self.0
            .lock()
            .unwrap()
            .entry(symbol.into())
            .or_default()
            .insert(
                id,
                Subscription {
                    feed,
                    engine: Arc::downgrade(&run.engine),
                    wake: run.control.wake.clone(),
                },
            );
    }
    pub(super) fn remove(&self, symbol: &str, id: u64) {
        let mut jobs = self.0.lock().unwrap();
        if let Some(legs) = jobs.get_mut(symbol) {
            legs.remove(&id);
            if legs.is_empty() {
                jobs.remove(symbol);
            }
        }
    }
    fn deliver(&self, symbol: &str, mut f: impl FnMut(&mut Feed, &Executor) -> bool) {
        let jobs = self.0.lock().unwrap();
        if let Some(legs) = jobs.get(symbol) {
            for sub in legs.values() {
                if let Some(engine) = sub.engine.upgrade() {
                    if f(&mut sub.feed.lock().unwrap(), &engine) {
                        sub.wake.notify_one();
                    }
                }
            }
        }
    }
    pub(super) fn decision(&self, symbol: &str, leg: u64, ticket: u64) -> Option<PyPrice> {
        self.0
            .lock()
            .unwrap()
            .get(symbol)?
            .get(&leg)?
            .feed
            .lock()
            .unwrap()
            .decision(ticket)
    }
    pub(in crate::runtime) fn quote(&self, q: &PyPrice) {
        self.deliver(&q.row.0, |feed, e| feed.quote(e, q));
    }
    pub(in crate::runtime) fn trade(&self, symbol: &str, t: MarketTrade) {
        self.deliver(symbol, |feed, e| feed.trade(e, t));
    }
}

// 每条执行腿独占订阅。仅逐帧消费者需要队列，盘口和决策证据共享不可变快照。
pub(super) struct Feed {
    run: String,
    leg: u64,
    symbol: String,
    quotes: crate::runtime::quotes::Quotes,
    unread: bool,
    incremental: bool,
    serial: u64,
    streams: HashMap<u64, VecDeque<PyPrice>>,
    market: Option<VecDeque<MarketTrade>>,
    decisions: HashMap<u64, PyPrice>,
}

impl Feed {
    pub(super) fn new(
        run: String,
        leg: u64,
        symbol: String,
        quotes: crate::runtime::quotes::Quotes,
    ) -> Self {
        Self {
            run,
            leg,
            symbol,
            quotes,
            unread: false,
            incremental: false,
            serial: 0,
            streams: HashMap::new(),
            market: None,
            decisions: HashMap::new(),
        }
    }
    pub(super) fn quote(&mut self, engine: &Executor, data: &PyPrice) -> bool {
        debug_assert_eq!(data.row.0, self.symbol);
        let volume = if self.incremental {
            data.known_volume()
        } else {
            Some(0.)
        };
        let mut notify = !self.unread || self.incremental;
        for queue in self.streams.values_mut() {
            notify |= queue.is_empty();
            queue.push_back(data.clone());
        }
        self.unread = true;
        notify
            && engine
                .driver()
                .market_event(&self.run, self.leg, false, volume)
    }
    pub(super) fn trade(&mut self, engine: &Executor, trade: MarketTrade) -> bool {
        let Some(queue) = self.market.as_mut() else {
            return false;
        };
        queue.push_back(trade);
        queue.len() == 1
            && engine
                .driver()
                .market_event(&self.run, self.leg, true, Some(0.))
    }
    #[cfg(feature = "python")]
    pub(super) fn latest(&mut self, py: Python<'_>) -> Option<Py<PyPrice>> {
        self.unread = false;
        self.quotes
            .get(&self.symbol)
            .map(|v| Py::new(py, v).unwrap())
    }
    pub(super) fn open_stream(&mut self) -> u64 {
        self.serial += 1;
        self.streams.insert(self.serial, VecDeque::new());
        self.serial
    }
    pub(super) fn close_stream(&mut self, id: u64) {
        self.streams.remove(&id);
    }
    pub(super) fn pop_quote(&mut self, id: u64) -> Option<PyPrice> {
        self.streams.get_mut(&id)?.pop_front()
    }
    pub(super) fn open_market(&mut self) -> bool {
        if self.market.is_some() {
            return false;
        }
        self.market = Some(VecDeque::new());
        true
    }
    pub(super) fn close_market(&mut self) -> bool {
        self.market.take().is_some()
    }
    pub(super) fn close(&mut self) -> bool {
        self.streams.clear();
        self.close_market()
    }
    pub(super) fn pop_trade(&mut self) -> Option<MarketTrade> {
        self.market.as_mut()?.pop_front()
    }

    pub(super) fn quote_ready(&self, stream: Option<u64>) -> bool {
        match stream {
            Some(id) => self.streams.get(&id).is_some_and(|q| !q.is_empty()),
            None => self.unread,
        }
    }
    pub(super) fn market_ready(&self) -> bool {
        self.market.as_ref().is_some_and(|q| !q.is_empty())
    }
    #[cfg(feature = "python")]
    pub(super) fn volume(&mut self, engine: &Executor) -> PyResult<(Option<f64>, bool)> {
        let data = self
            .quotes
            .get(&self.symbol)
            .ok_or_else(|| PyValueError::new_err("无市场量观测起点"))?;
        let q = &data;
        let (value, at) = if q.volume_is_cumulative {
            (q.known_volume(), Some(q.timestamp))
        } else {
            (Some(0.), None)
        };
        let total = engine.strategy_volume(&self.run, self.leg, value, at)?;
        self.incremental = at.is_none();
        Ok((total, self.incremental))
    }
    pub(super) fn request(
        &mut self,
        engine: &Executor,
        intent: Intent,
        deadline: Option<f64>,
        quote: Option<PyPrice>,
    ) -> crate::runtime::Result<u64> {
        let ticket = engine.driver().request(
            &mut engine.ledger.lock(),
            &self.run,
            self.leg,
            intent,
            deadline,
        )?;
        if let Some(data) = quote {
            self.decisions.insert(ticket, data);
        }
        Ok(ticket)
    }
    pub(super) fn decision(&self, ticket: u64) -> Option<PyPrice> {
        self.decisions.get(&ticket).cloned()
    }
    pub(super) fn forget(&mut self, ticket: u64) {
        self.decisions.remove(&ticket);
    }
}
