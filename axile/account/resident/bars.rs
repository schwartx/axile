//! 每个订阅只保留当前窗口。跨窗推送和账户时钟在同一队列锁内封口，先到者取走窗口。
use super::*;
use crate::runtime::clock::local;
use axile_accounting::market::ProductSession;

#[derive(Clone, Debug, Serialize)]
pub struct Bar {
    pub start_us: i64,
    pub end_us: i64,
    pub open: f64,
    pub high: f64,
    pub low: f64,
    pub close: f64,
    pub ticks: u64,
}

// 旧柜台未声明口径时 last_price 是最新成交价。中间价等盘口报价只能使用明确的成交字段。
pub(super) fn quote_price(q: &PriceData) -> Option<f64> {
    match q.price_basis.as_str() {
        "" | "last" => Some(q.row.1),
        _ => q.last_trade_price,
    }
}

pub(super) struct Bars {
    schedule: MarketSchedule,
    width_us: i64,
    observed_from: i64,
    current: Option<Window>,
}

// 逐笔与盘口可能交错到达。只有未封口的窗口需要记住首尾样本时间。
struct Window {
    bar: Bar,
    first_us: i64,
    last_us: i64,
}

impl Window {
    fn observe(&mut self, us: i64, price: f64) {
        if us < self.bar.start_us {
            return;
        }
        if us < self.first_us {
            self.first_us = us;
            self.bar.open = price;
        }
        if us >= self.last_us {
            self.last_us = us;
            self.bar.close = price;
        }
        self.bar.high = self.bar.high.max(price);
        self.bar.low = self.bar.low.min(price);
        self.bar.ticks += 1;
    }
}

impl Bars {
    pub fn new(schedule: MarketSchedule, minutes: u32) -> Self {
        Self {
            schedule,
            width_us: i64::from(minutes) * 60_000_000,
            observed_from: i64::MAX,
            current: None,
        }
    }

    pub fn reset(&mut self, now: i64) {
        self.current = None;
        self.observed_from = now;
    }

    pub fn deadline(&self) -> Option<i64> {
        self.current.as_ref().map(|w| w.bar.end_us)
    }

    pub fn seal(&mut self, now: i64) -> Option<Bar> {
        let bar = self.current.take_if(|w| now >= w.bar.end_us)?.bar;
        self.observed_from = bar.end_us;
        Some(bar)
    }

    pub fn observe(&mut self, symbol: &str, us: i64, price: Option<f64>) -> Result<Option<Bar>> {
        if us < self.observed_from {
            return Ok(None);
        }
        // 报价时间可封口，即使该帧只含盘口，不能计入成交价。
        let closed = self.seal(us);
        let Some(price) = price.filter(|p| p.is_finite() && *p > 0.) else {
            return Ok(closed);
        };
        if let Some(window) = &mut self.current {
            window.observe(us, price);
            return Ok(closed);
        }
        let start = us / self.width_us * self.width_us;
        // 首次启动、重连、断流后的残缺窗口，以及已封口的迟到样本都不补发。
        if start < self.observed_from {
            return Ok(closed);
        }
        let point = local(us);
        let market = self
            .schedule
            .market_session(point, &self.schedule.windows(|_| false));
        if let ProductSession::Open(end) = market
            .product_session(symbol, point)
            .map_err(Error::invalid)?
        {
            let limit = start + self.width_us;
            self.current = Some(Window {
                first_us: us,
                last_us: us,
                bar: Bar {
                    start_us: start,
                    end_us: end.map_or(limit, |s| (s * 1_000_000).min(limit)),
                    open: price,
                    high: price,
                    low: price,
                    close: price,
                    ticks: 1,
                },
            });
        }
        Ok(closed)
    }
}
