//! 交易算法订阅的逐笔行情与决策快照。
use super::driver::Leg;
use crate::runtime::plugins::Inbox;
use crate::runtime::price::PriceData;
use axile_accounting::engine::TradingEvent;
use std::collections::HashMap;
use std::sync::Arc;
type MarketTrade = (i64, f64, f64, bool);

#[derive(Default)]
enum Volume {
    #[default]
    Idle,
    Delta(f64),
    Trades(f64),
    Cumulative {
        start: f64,
        last: f64,
        time: i64,
    },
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

// 最新盘口由账户保存。仅逐帧消费者保留队列，行情与决策证据共享不可变快照。
#[derive(Default)]
pub struct Market {
    unread: bool,
    volume: Volume,
    serial: u64,
    // 从队尾往前数未读帧。新流从零开始，最慢的流决定保留多少帧。
    streams: HashMap<u64, usize>,
    frames: Inbox<Arc<PriceData>>,
    ticks: Option<Inbox<MarketTrade>>,
    decisions: HashMap<u64, Arc<PriceData>>,
}

impl Leg {
    pub(in crate::runtime) fn decision(
        &self,
        owner: u64,
        leg: u64,
        ticket: u64,
    ) -> Option<Arc<PriceData>> {
        if self.run.engine.owner != owner || self.api.leg() != Some(leg) {
            return None;
        }
        self.market.lock().unwrap().decisions.get(&ticket).cloned()
    }

    // 与 watch 使用相同的锁序。快照只更新累计量，不能产生逐帧输入或唤醒算法。
    pub(in crate::runtime) fn market_quote(&self, q: &PriceData, pushed: Option<&Arc<PriceData>>) {
        let mut market = self.market.lock().unwrap();
        market.volume.observe(q, pushed.is_some());
        let Some(push) = pushed else { return };
        let mut ready = !market.unread;
        market.unread = true;
        if !market.streams.is_empty() {
            market.frames.push(push.clone());
            for unread in market.streams.values_mut() {
                ready |= *unread == 0;
                *unread += 1;
            }
        }
        if ready {
            self.notify_market(TradingEvent::Quote);
        }
    }

    fn notify_market(&self, event: TradingEvent) {
        if self.api.notify(&mut self.run.engine.driver(), event) {
            self.signal();
        }
    }

    pub(in crate::runtime) fn market_tick(&self, trade: MarketTrade) {
        let mut market = self.market.lock().unwrap();
        if let Volume::Trades(total) = &mut market.volume {
            *total += trade.2;
        }
        if let Some(queue) = &mut market.ticks {
            if queue.push(trade) {
                self.notify_market(TradingEvent::MarketTrade);
            }
        }
    }
}

impl Market {
    pub(in crate::runtime) fn volume_lost(&mut self, trades: bool) {
        if matches!(
            (trades, &self.volume),
            (true, Volume::Trades(_)) | (false, Volume::Delta(_) | Volume::Cumulative { .. })
        ) {
            self.volume = Volume::Lost;
        }
    }
    pub(super) fn latest(&mut self, leg: &Leg) -> Option<PriceData> {
        self.unread = false;
        leg.run.engine.quotes.get(leg.symbol())
    }
    pub fn open_stream(&mut self) -> u64 {
        self.serial += 1;
        self.streams.insert(self.serial, 0);
        self.serial
    }
    pub fn close_stream(&mut self, id: u64) {
        self.streams.remove(&id);
        self.trim_frames();
    }
    fn trim_frames(&mut self) {
        let keep = self.streams.values().copied().max().unwrap_or(0);
        self.frames.queue.drain(..self.frames.queue.len() - keep);
    }
    pub fn pop_quote(&mut self, id: u64) -> Option<PriceData> {
        let unread = self.streams.get_mut(&id)?;
        let index = self.frames.queue.len() - *unread;
        let frame = self.frames.queue.get(index)?.clone();
        *unread -= 1;
        if index == 0 {
            self.trim_frames();
        }
        Some(Arc::unwrap_or_clone(frame))
    }
    pub fn open_market(&mut self) -> bool {
        if self.ticks.is_some() {
            return false;
        }
        self.ticks = Some(Inbox::default());
        true
    }
    pub fn close_market(&mut self) {
        self.ticks = None;
    }
    pub fn pop_trade(&mut self) -> Option<MarketTrade> {
        self.ticks.as_mut()?.pop()
    }

    pub fn quote_ready(&self, stream: Option<u64>) -> bool {
        match stream {
            Some(id) => self.streams.get(&id).is_some_and(|&n| n > 0),
            None => self.unread,
        }
    }
    pub fn market_ready(&self) -> bool {
        self.ticks.as_ref().is_some_and(|q| !q.queue.is_empty())
    }
    pub fn abort_volume(&mut self) {
        self.volume = Volume::Idle;
    }
    pub(super) fn volume(&mut self, leg: &Leg) -> Result<Option<f64>, &'static str> {
        match self.volume {
            Volume::Trades(total) | Volume::Delta(total) => return Ok(Some(total)),
            Volume::Cumulative { start, last, .. } => return Ok(Some(last - start)),
            Volume::Lost => return Err("市场成交量观测已中断"),
            Volume::Idle => {}
        }
        let q = leg
            .run
            .engine
            .quotes
            .get(leg.symbol())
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
