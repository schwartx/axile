//! 交易算法订阅的逐笔行情与决策快照。
use super::{driver::Run, executor::Executor};
use crate::runtime::price::PriceData;
use axile_accounting::engine::{Command, Intent};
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

pub(super) type SharedFeed = Arc<Mutex<Feed>>;

// 同一账户一次只执行一轮。每个品种上一条腿结束后才能启动下一条。
#[derive(Default)]
pub(in crate::runtime) struct Streams(Mutex<HashMap<String, SharedFeed>>);

impl Streams {
    pub(super) fn register(&self, run: &Run, cmd: &Command) -> SharedFeed {
        let feed = Arc::new(Mutex::new(Feed::new(run, cmd)));
        self.0
            .lock()
            .unwrap()
            .insert(cmd.symbol.clone(), feed.clone());
        feed
    }
    pub(super) fn remove(&self, symbol: &str) {
        self.0.lock().unwrap().remove(symbol);
    }
    pub(super) fn clear(&self) {
        self.0.lock().unwrap().clear();
    }
    fn get(&self, symbol: &str) -> Option<SharedFeed> {
        self.0.lock().unwrap().get(symbol).cloned()
    }
    pub(super) fn decision(&self, symbol: &str, leg: u64, ticket: u64) -> Option<PriceData> {
        let feed = self.get(symbol)?;
        let feed = feed.lock().unwrap();
        if feed.leg != leg {
            return None;
        }
        feed.decisions.get(&ticket).cloned()
    }
    pub(in crate::runtime) fn quote(&self, q: &PriceData) {
        if let Some(feed) = self.get(&q.row.0) {
            feed.lock().unwrap().quote(q);
        }
    }
    pub(in crate::runtime) fn trade(&self, symbol: &str, t: MarketTrade) {
        if let Some(feed) = self.get(symbol) {
            feed.lock().unwrap().trade(t);
        }
    }
    pub(in crate::runtime) fn volume_lost(&self, trades: bool) {
        for feed in self.0.lock().unwrap().values() {
            let mut feed = feed.lock().unwrap();
            if matches!(
                (trades, &feed.volume),
                (true, Volume::Trades(_)) | (false, Volume::Delta(_))
            ) {
                feed.volume = Volume::Lost;
            }
        }
    }
}

// 每条执行腿独占订阅。仅逐帧消费者需要队列，盘口和决策证据共享不可变快照。
pub(super) struct Feed {
    run: String,
    leg: u64,
    symbol: String,
    engine: Arc<Executor>,
    wake: Arc<tokio::sync::Notify>,
    unread: bool,
    volume: Volume,
    serial: u64,
    streams: HashMap<u64, VecDeque<PriceData>>,
    market: Option<VecDeque<MarketTrade>>,
    decisions: HashMap<u64, PriceData>,
}

impl Feed {
    fn new(run: &Run, cmd: &Command) -> Self {
        Self {
            run: run.key.clone(),
            leg: cmd.leg,
            symbol: cmd.symbol.clone(),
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
    fn notify(&self, trade: bool) {
        if self
            .engine
            .driver()
            .market_event(&self.run, self.leg, trade)
        {
            self.wake.notify_one();
        }
    }
    fn quote(&mut self, data: &PriceData) {
        debug_assert_eq!(data.row.0, self.symbol);
        if let Volume::Delta(total) = &mut self.volume {
            match data.known_volume() {
                Some(n) if !data.volume_is_cumulative && n >= 0. => *total += n,
                _ => self.volume = Volume::Lost,
            }
        }
        let mut notify = !self.unread;
        for queue in self.streams.values_mut() {
            notify |= queue.is_empty();
            queue.push_back(data.clone());
        }
        self.unread = true;
        if notify {
            self.notify(false);
        }
    }
    fn trade(&mut self, trade: MarketTrade) {
        if let Volume::Trades(total) = &mut self.volume {
            *total += trade.2;
        }
        if let Some(queue) = self.market.as_mut() {
            queue.push_back(trade);
            if queue.len() == 1 {
                self.notify(true);
            }
        }
    }
    pub(super) fn latest(&mut self) -> Option<PriceData> {
        self.unread = false;
        self.engine.quotes.get(&self.symbol)
    }
    pub(super) fn open_stream(&mut self) -> u64 {
        self.serial += 1;
        self.streams.insert(self.serial, VecDeque::new());
        self.serial
    }
    pub(super) fn close_stream(&mut self, id: u64) {
        self.streams.remove(&id);
    }
    pub(super) fn pop_quote(&mut self, id: u64) -> Option<PriceData> {
        self.streams.get_mut(&id)?.pop_front()
    }
    pub(super) fn open_market(&mut self) -> bool {
        if self.market.is_some() {
            return false;
        }
        self.market = Some(VecDeque::new());
        true
    }
    pub(super) fn close_market(&mut self) {
        self.market = None;
    }
    pub(super) fn close(&mut self) {
        self.streams.clear();
        self.close_market();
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
    pub(super) fn abort_volume(&mut self) {
        self.volume = Volume::Idle;
    }
    pub(super) fn volume(&mut self) -> Result<Option<f64>, &'static str> {
        match self.volume {
            Volume::Trades(total) | Volume::Delta(total) => return Ok(Some(total)),
            Volume::Lost => return Err("市场成交量观测已中断"),
            _ => {}
        }
        let q = self
            .engine
            .quotes
            .get(&self.symbol)
            .ok_or("无市场量观测起点")?;
        if !q.volume_is_cumulative && matches!(self.volume, Volume::Idle) {
            if !q.volume_known {
                // 确认订阅期间也会收到成交或断流，先记下本腿的观测起点。
                self.volume = Volume::Trades(0.);
                return Ok(None);
            }
            self.volume = Volume::Delta(0.);
            return Ok(Some(0.));
        }
        // 累计量从本腿首次取数开始，迟到帧不能倒退起点，新帧回退后本腿不再可用。
        if let Some(n) = q
            .known_volume()
            .filter(|n| q.volume_is_cumulative && *n >= 0.)
        {
            let at = q.timestamp;
            match &mut self.volume {
                Volume::Idle => {
                    self.volume = Volume::Cumulative {
                        start: n,
                        last: n,
                        time: at,
                    };
                    return Ok(Some(0.));
                }
                Volume::Cumulative { start, last, time } => {
                    if at < *time || at == *time && n <= *last {
                        return Ok(Some(*last - *start));
                    }
                    if n >= *last {
                        *last = n;
                        *time = at;
                        return Ok(Some(n - *start));
                    }
                }
                _ => {}
            }
        }
        self.volume = Volume::Lost;
        Err("市场成交量缺失或累计量已重置")
    }
    pub(super) fn request(
        &mut self,
        intent: Intent,
        deadline: Option<f64>,
        quote: Option<PriceData>,
    ) -> crate::runtime::Result<u64> {
        let ticket = self.engine.driver().request(
            &mut self.engine.ledger.lock(),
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
    pub(super) fn forget(&mut self, ticket: u64) {
        self.decisions.remove(&ticket);
    }
}
