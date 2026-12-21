//! 交易算法订阅的逐笔行情与决策快照。
use super::{executor::Executor, ledger::error};
use crate::runtime::price::PyPrice;
use axile_accounting::engine::Intent;
use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;
use std::collections::{HashMap, VecDeque};

// 每条执行腿独占订阅。仅逐帧消费者需要队列，盘口和决策证据共享不可变快照。
pub(super) struct Feed {
    run: String,
    leg: u64,
    symbol: String,
    quotes: crate::runtime::quotes::Quotes,
    unread: bool,
    incremental: bool,
    serial: u64,
    streams: HashMap<u64, VecDeque<Py<PyPrice>>>,
    market: Option<VecDeque<Py<PyAny>>>,
    decisions: HashMap<u64, Py<PyPrice>>,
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
    pub(super) fn quote(&mut self, py: Python<'_>, engine: &Executor, quote: Py<PyPrice>) -> bool {
        let data = quote.get();
        if data.row.0 != self.symbol {
            return false;
        }
        let volume = if self.incremental {
            data.known_volume()
        } else {
            Some(0.)
        };
        let mut notify = !self.unread || self.incremental;
        for queue in self.streams.values_mut() {
            notify |= queue.is_empty();
            queue.push_back(quote.clone_ref(py));
        }
        self.unread = true;
        notify
            && engine
                .driver()
                .market_event(&self.run, self.leg, false, volume)
    }
    pub(super) fn trade(&mut self, engine: &Executor, trade: Py<PyAny>) -> bool {
        let Some(queue) = self.market.as_mut() else {
            return false;
        };
        queue.push_back(trade);
        queue.len() == 1
            && engine
                .driver()
                .market_event(&self.run, self.leg, true, Some(0.))
    }
    pub(super) fn latest(&mut self, py: Python<'_>) -> Option<Py<PyPrice>> {
        self.unread = false;
        self.quotes.get(py, &self.symbol)
    }
    pub(super) fn open_stream(&mut self) -> u64 {
        self.serial += 1;
        self.streams.insert(self.serial, VecDeque::new());
        self.serial
    }
    pub(super) fn close_stream(&mut self, id: u64) {
        self.streams.remove(&id);
    }
    pub(super) fn pop_quote(&mut self, id: u64) -> Option<Py<PyPrice>> {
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
    pub(super) fn pop_trade(&mut self) -> Option<Py<PyAny>> {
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
    pub(super) fn volume(
        &mut self,
        py: Python<'_>,
        engine: &Executor,
    ) -> PyResult<(Option<f64>, bool)> {
        let data = self
            .quotes
            .get(py, &self.symbol)
            .ok_or_else(|| PyValueError::new_err("无市场量观测起点"))?;
        let q = data.get();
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
        quote: Option<Py<PyPrice>>,
    ) -> PyResult<u64> {
        let ticket = engine
            .driver()
            .request(
                &mut engine.ledger.lock(),
                &self.run,
                self.leg,
                intent,
                deadline,
            )
            .map_err(error)?;
        if let Some(data) = quote {
            self.decisions.insert(ticket, data);
        }
        Ok(ticket)
    }
    pub(super) fn decision(&self, py: Python<'_>, ticket: u64) -> Option<Py<PyPrice>> {
        self.decisions.get(&ticket).map(|q| q.clone_ref(py))
    }
    pub(super) fn forget(&mut self, ticket: u64) {
        self.decisions.remove(&ticket);
    }
}
