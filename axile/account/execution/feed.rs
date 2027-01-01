//! 交易算法订阅的逐笔行情与决策快照。
use super::{driver::Run, executor::Executor};
use crate::runtime::price::PriceData;
use axile_accounting::engine::{TradingApi, TradingEvent};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
type MarketTrade = (i64, f64, f64, bool);

enum Volume {
    Idle,
    Delta(f64),
    Trades(f64),
    Cumulative { start: f64, last: f64, time: i64 },
    Lost,
}

impl Volume {
    // 只在首读建立基线。之后每份已接受的累计量都参与核对，不能等下一次轮询。
    fn observe(&mut self, data: &PriceData, pushed: bool) {
        match self {
            Self::Delta(total) if pushed => match data.known_volume() {
                Some(n) if !data.volume_is_cumulative && n >= 0. => *total += n,
                _ => *self = Self::Lost,
            },
            Self::Cumulative { last, time, .. } if data.timestamp >= *time => {
                let Some(n) = data
                    .known_volume()
                    .filter(|n| data.volume_is_cumulative && *n >= 0.)
                else {
                    *self = Self::Lost;
                    return;
                };
                if n >= *last {
                    *last = n;
                    *time = data.timestamp;
                } else if data.timestamp > *time {
                    *self = Self::Lost;
                }
            }
            _ => {}
        }
    }
}

pub type SharedFeed = Arc<Mutex<Feed>>;

// 每条执行腿独占订阅。仅逐帧消费者需要队列，盘口和决策证据共享不可变快照。
pub struct Feed {
    api: TradingApi,
    engine: Arc<Executor>,
    wake: Arc<tokio::sync::Notify>,
    unread: bool,
    volume: Volume,
    serial: u64,
    streams: HashMap<u64, VecDeque<Arc<PriceData>>>,
    market: Option<VecDeque<MarketTrade>>,
    decisions: HashMap<u64, Arc<PriceData>>,
}

impl Feed {
    pub(in crate::runtime) fn new(run: &Run, api: TradingApi) -> Self {
        Self {
            api,
            engine: run.engine.clone(),
            wake: run.control.wake.clone(),
            unread: false,
            volume: Volume::Idle,
            serial: 0,
            streams: HashMap::new(),
            market: None,
            decisions: HashMap::new(),
        }
    }
    fn notify(&self, event: TradingEvent) {
        if self.api.notify(&mut self.engine.driver(), event) {
            self.wake.notify_one();
        }
    }
    pub(in crate::runtime) fn decision(
        &self,
        owner: u64,
        leg: u64,
        ticket: u64,
    ) -> Option<Arc<PriceData>> {
        if self.engine.owner != owner || self.api.leg() != Some(leg) {
            return None;
        }
        self.decisions.get(&ticket).cloned()
    }
    pub(in crate::runtime) fn snapshot(&mut self, q: &PriceData) {
        self.volume.observe(q, false);
    }
    pub(in crate::runtime) fn volume_lost(&mut self, trades: bool) {
        if matches!(
            (trades, &self.volume),
            (true, Volume::Trades(_)) | (false, Volume::Delta(_) | Volume::Cumulative { .. })
        ) {
            self.volume = Volume::Lost;
        }
    }
    pub(in crate::runtime) fn quote(&mut self, data: &Arc<PriceData>) {
        debug_assert_eq!(data.row.0, self.api.owner().symbol);
        self.volume.observe(data, true);
        let mut notify = !self.unread;
        for queue in self.streams.values_mut() {
            notify |= queue.is_empty();
            queue.push_back(data.clone());
        }
        self.unread = true;
        if notify {
            self.notify(TradingEvent::Quote);
        }
    }
    pub(in crate::runtime) fn trade(&mut self, trade: MarketTrade) {
        if let Volume::Trades(total) = &mut self.volume {
            *total += trade.2;
        }
        if let Some(queue) = self.market.as_mut() {
            queue.push_back(trade);
            if queue.len() == 1 {
                self.notify(TradingEvent::MarketTrade);
            }
        }
    }
    pub fn latest(&mut self) -> Option<PriceData> {
        self.unread = false;
        self.engine.quotes.get(&self.api.owner().symbol)
    }
    pub fn open_stream(&mut self) -> u64 {
        self.serial += 1;
        self.streams.insert(self.serial, VecDeque::new());
        self.serial
    }
    pub fn close_stream(&mut self, id: u64) {
        self.streams.remove(&id);
    }
    pub fn pop_quote(&mut self, id: u64) -> Option<PriceData> {
        self.streams
            .get_mut(&id)?
            .pop_front()
            .map(Arc::unwrap_or_clone)
    }
    pub fn open_market(&mut self) -> bool {
        if self.market.is_some() {
            return false;
        }
        self.market = Some(VecDeque::new());
        true
    }
    pub fn close_market(&mut self) {
        self.market = None;
    }
    pub fn close(&mut self) {
        self.streams.clear();
        self.close_market();
    }
    pub fn pop_trade(&mut self) -> Option<MarketTrade> {
        self.market.as_mut()?.pop_front()
    }

    pub fn quote_ready(&self, stream: Option<u64>) -> bool {
        match stream {
            Some(id) => self.streams.get(&id).is_some_and(|q| !q.is_empty()),
            None => self.unread,
        }
    }
    pub fn market_ready(&self) -> bool {
        self.market.as_ref().is_some_and(|q| !q.is_empty())
    }
    pub fn abort_volume(&mut self) {
        self.volume = Volume::Idle;
    }
    pub fn volume(&mut self) -> Result<Option<f64>, &'static str> {
        match self.volume {
            Volume::Trades(total) | Volume::Delta(total) => return Ok(Some(total)),
            Volume::Cumulative { start, last, .. } => return Ok(Some(last - start)),
            Volume::Lost => return Err("市场成交量观测已中断"),
            Volume::Idle => {}
        }
        let q = self
            .engine
            .quotes
            .get(&self.api.owner().symbol)
            .ok_or("无市场量观测起点")?;
        self.volume = if q.volume_is_cumulative {
            let Some(n) = q.known_volume().filter(|n| *n >= 0.) else {
                self.volume = Volume::Lost;
                return Err("市场成交量缺失或累计量已重置");
            };
            Volume::Cumulative {
                start: n,
                last: n,
                time: q.timestamp,
            }
        } else if q.volume_known {
            Volume::Delta(0.)
        } else {
            // 确认订阅期间也会收到成交或断流，先记下本腿的观测起点。
            self.volume = Volume::Trades(0.);
            return Ok(None);
        };
        Ok(Some(0.))
    }
    pub(super) fn remember(&mut self, ticket: u64, decision: PriceData) {
        self.decisions.insert(ticket, Arc::new(decision));
    }
    pub fn forget(&mut self, ticket: u64) {
        self.decisions.remove(&ticket);
    }
}
