//! 一批定量共享行情时钟与连接状态，下单前按当时的会话重新校验。
use super::PriceData;
use crate::runtime::Account;
use axile_accounting::{china_stock, market::MarketSchedule};

pub const MAX_AGE: f64 = 30.;
pub const FUTURE: f64 = 1.;

type Issue = Option<&'static str>;

pub(in crate::runtime) fn quote_time_error(
    timestamp_ms: i64,
    now: f64,
    max_age: f64,
    future_tolerance: f64,
) -> Issue {
    if !now.is_finite() || timestamp_ms <= 0 {
        // @trace 行情时间无效
        trace!(timestamp_ms, now);
        return Some("行情时间无效");
    }
    let age = now - timestamp_ms as f64 / 1000.;
    if age < -future_tolerance {
        // @trace 行情时间超出允许的提前量
        trace!(timestamp_ms, now, age, future_tolerance);
        return Some("行情时间超前");
    }
    (age > max_age).then(|| {
        // @trace 行情已过期
        trace!(timestamp_ms, now, age, max_age);
        "行情已过期"
    })
}

// 信号只依赖指定一侧。实际委托仍走完整盘口校验。
fn trigger_side(q: &PriceData, purpose: &str) -> Result<f64, &'static str> {
    let bid = purpose == "bid";
    let side = if bid { &q.row.2 } else { &q.row.3 };
    if !super::valid_side(side, bid)
        || q.row
            .2
            .first()
            .zip(q.row.3.first())
            .is_some_and(|(b, a)| b.0 > a.0 && a.0 > 0.)
    {
        return Err("触发侧盘口无效");
    }
    Ok(side[0].0)
}

pub fn market_data_error(
    quote: Option<&PriceData>,
    now: f64,
    max_age: f64,
    purpose: &str,
    stock: bool,
    future_tolerance: f64,
) -> Issue {
    let Some(q) = quote else {
        // @trace 暂时没有可用行情
        trace!(now);
        return Some("行情未就绪");
    };
    let (symbol, last, bids, asks, ..) = q.row.as_ref();
    if let Some(e) = quote_time_error(q.timestamp, now, max_age, future_tolerance) {
        return Some(e);
    }
    if stock {
        let current = (now / 60.).floor() as i64 + 480;
        let quoted = q.timestamp.div_euclid(60_000) + 480;
        if current.div_euclid(1440) != quoted.div_euclid(1440) {
            // @trace 行情不属于当前交易日
            trace!(symbol, current, quoted);
            return Some("行情不属于当前交易日");
        }
        let phase = china_stock::phase(current.rem_euclid(1440) as u16);
        if china_stock::is_auction(phase)
            && china_stock::phase(quoted.rem_euclid(1440) as u16) != phase
        {
            // @trace 行情不属于当前竞价阶段
            trace!(symbol, current, quoted);
            return Some("行情不属于当前竞价阶段");
        }
    }
    if purpose == "sizing" {
        let price = if stock {
            q.stock_reference_price()
        } else {
            *last
        };
        return reference_error(symbol, price);
    }
    if matches!(purpose, "bid" | "ask") {
        return trigger_side(q, purpose).err();
    }
    (!q.book_valid()).then(|| {
        // @trace 缺少真实盘口
        trace!(symbol, bids = bids.len(), asks = asks.len());
        "缺少真实盘口"
    })
}

fn reference_error(symbol: &str, price: f64) -> Issue {
    (!price.is_finite() || price <= 0.).then(|| {
        // @trace 参考价格无效
        trace!(symbol, price);
        "参考价格无效"
    })
}

pub fn price_in_bounds(price: f64, tick: f64, lower: f64, upper: f64) -> bool {
    if ![price, tick, lower, upper].into_iter().all(f64::is_finite) {
        // @trace 价格或校验参数不是有限数值
        trace!(price, tick, lower, upper);
        return false;
    }
    if tick <= 0. || lower <= 0. || lower > upper {
        // @trace 最小变动价位或涨跌停区间无效
        trace!(price, tick, lower, upper);
        return false;
    }
    if !(lower..=upper).contains(&price) {
        // @trace 价格超出涨跌停范围
        trace!(price, tick, lower, upper);
        return false;
    }
    let units = price / tick;
    let valid = (units - units.round()).abs() <= 1e-7;
    // @trace $定价依据
    trace!(price, tick, lower, upper, valid);
    valid
}

impl PriceData {
    pub fn freshness_error(&self, now: f64) -> Issue {
        let (symbol, ..) = self.row.as_ref();
        if !self.received_at.is_finite() {
            // @trace 行情接收时间无效
            trace!(symbol, self.received_at);
            return Some("行情接收时间无效");
        }
        if let Some(reason) = quote_time_error(self.timestamp, now, MAX_AGE, FUTURE) {
            return Some(reason);
        }
        let age = now - self.received_at;
        if self.received_at <= 0. || !(0. ..=MAX_AGE).contains(&age) {
            // @trace 行情接收时间校验失败
            trace!(symbol, self.received_at, now, age, MAX_AGE);
            return Some(if self.received_at <= 0. {
                "行情接收时间无效"
            } else if age < 0. {
                "行情接收时间超前"
            } else {
                "行情接收时间已过期"
            });
        }
        None
    }
}

pub fn ctp_market_data_error(
    quote: Option<&PriceData>,
    now: f64,
    trading_day: &str,
    purpose: &str,
) -> Issue {
    let Some(q) = quote else {
        // @trace 暂时没有可用行情
        trace!(now);
        return Some("行情未就绪");
    };
    let (symbol, last, bids, asks, ..) = q.row.as_ref();
    if q.trading_day != trading_day {
        // @trace 行情交易日不匹配
        trace!(symbol, day = q.trading_day, trading_day);
        return Some("行情交易日不匹配");
    }
    if let Some(error) = q.freshness_error(now) {
        return Some(error);
    }
    if purpose == "sizing" {
        return reference_error(symbol, *last);
    }
    let trigger = matches!(purpose, "bid" | "ask");
    if !trigger && !q.book_valid() {
        // @trace 缺少有效双边盘口
        trace!(symbol, bids = bids.len(), asks = asks.len());
        return Some("缺少有效双边盘口");
    }
    let (lower, upper) = (q.lower_limit_price, q.upper_limit_price);
    let tick = q.price_tick.unwrap_or(0.);
    if ![lower, upper, tick].into_iter().all(f64::is_finite) {
        // @trace 价格限制中有非有限值
        trace!(symbol, lower, upper, q.price_tick);
        return Some("涨跌停或最小变价单位无效");
    }
    if lower <= 0. || lower > upper || tick <= 0. {
        // @trace 缺少有效的价格限制
        trace!(symbol, lower, upper, q.price_tick);
        return Some("缺少涨跌停或最小变价单位");
    }
    if trigger {
        return match trigger_side(q, purpose) {
            Ok(p) if price_in_bounds(p, tick, lower, upper) => None,
            _ => Some("触发侧盘口无效"),
        };
    }
    [*last, bids[0].0, asks[0].0]
        .into_iter()
        .any(|p| !price_in_bounds(p, tick, lower, upper))
        .then_some("盘口价格无效")
}

pub struct Validation {
    pub stock: bool,
    now: f64,
    trading_day: Option<String>,
    disconnected: bool,
    simulated_contract: bool,
}

impl Validation {
    pub fn new(account: &Account) -> Self {
        let mut v = Self::push(account, account.clock.time_us());
        v.disconnected = v.stock
            && account
                .broker_state()
                .ok()
                .flatten()
                .and_then(|s| s.market_status)
                .as_deref()
                == Some("disconnected");
        v
    }

    // 推送线程只读取本地交易日和业务钟，不回调柜台。
    pub fn push(account: &Account, at_us: i64) -> Self {
        Self {
            stock: account.market_schedule == MarketSchedule::CnStock,
            now: at_us as f64 / 1e6,
            simulated_contract: account.plugin.manifest["signal"] == true
                && account.market_schedule != MarketSchedule::CnStock,
            trading_day: (account.plugin.manifest["daily_limits"] == true)
                .then(|| account.ledger.lock().current_trading_day().to_owned()),
            disconnected: false,
        }
    }
    pub fn error(&self, symbol: &str, quote: Option<&PriceData>, purpose: &str) -> Issue {
        let received = quote.map(|q| q.row.0.as_str());
        if received.is_some_and(|value| value != symbol) {
            // @trace 行情品种不匹配
            trace!(symbol, received);
            return Some("行情品种不匹配");
        }
        // 合约模拟撮合要求买一低于卖一。锁盘时仍能触发保护，等有效盘口再退出。
        if self.simulated_contract
            && purpose == "order"
            && quote.is_some_and(|q| {
                q.row
                    .2
                    .first()
                    .zip(q.row.3.first())
                    .is_some_and(|(bid, ask)| bid.0 == ask.0)
            })
        {
            return Some("合约模拟盘口锁定");
        }
        if let Some(day) = &self.trading_day {
            return ctp_market_data_error(quote, self.now, day, purpose);
        }
        if self.disconnected {
            // @trace 行情通道已断开
            trace!(symbol);
            return Some("掘金行情通道已断开");
        }
        market_data_error(quote, self.now, MAX_AGE, purpose, self.stock, FUTURE)
    }
}

#[test]
fn invalid_ctp_quote_blocks_both_sizing_and_submission() {
    let day = "20260909";
    for (sent, received_at, trading_day, last, valid) in [
        (100, 100., day, 100., true),
        (69, 100., day, 100., false),
        (100, 69., day, 100., false),
        (100, 100., "20260908", 100., false),
        (100, 100., day, 0., false),
    ] {
        let bids = vec![(99., 1.)];
        let asks = vec![(101., 1.)];
        let quote = PriceData {
            row: ("ag2612".into(), last, bids, asks, 10., 1000.).into(),
            timestamp: sent * 1000,
            received_at,
            trading_day: trading_day.into(),
            lower_limit_price: 80.,
            upper_limit_price: 120.,
            price_tick: Some(1.),
            ..Default::default()
        };
        let allowed = |purpose| ctp_market_data_error(Some(&quote), 100., day, purpose).is_none();
        assert_eq!(allowed("sizing"), valid);
        assert_eq!(allowed("order"), valid);
    }
}
