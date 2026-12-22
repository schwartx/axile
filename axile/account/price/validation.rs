//! 一批定量共享行情时钟与连接状态，下单前按当时的会话重新校验。
use super::PyPrice;
use crate::runtime::{
    watch::estimate::{
        DEFAULT_QUOTE_MAX_AGE_SECONDS as MAX_AGE, QUOTE_FUTURE_TOLERANCE_SECONDS as FUTURE,
    },
    Account,
};
use axile_accounting::{china_stock, market::MarketSchedule};
#[cfg(feature = "python")]
use pyo3::prelude::*;

type Issue = Option<&'static str>;

#[cfg_attr(feature = "python", pyfunction)]
#[cfg_attr(feature="python", pyo3(signature=(timestamp_ms, *, now, max_age, future_tolerance=FUTURE)))]
fn quote_time_error(timestamp_ms: i64, now: f64, max_age: f64, future_tolerance: f64) -> Issue {
    if !now.is_finite() || timestamp_ms <= 0 {
        return Some("行情时间无效");
    }
    let age = now - timestamp_ms as f64 / 1000.;
    if age < -future_tolerance {
        return Some("行情时间超前");
    }
    (age > max_age).then_some("行情已过期")
}

#[cfg_attr(feature = "python", pyfunction)]
#[cfg_attr(feature="python", pyo3(signature=(quote, *, now, max_age, purpose, stock=false, future_tolerance=FUTURE)))]
fn market_data_error(
    quote: Option<&PyPrice>,
    now: f64,
    max_age: f64,
    purpose: &str,
    stock: bool,
    future_tolerance: f64,
) -> Issue {
    let Some(q) = quote else {
        return Some("行情未就绪");
    };
    if let Some(e) = quote_time_error(q.timestamp, now, max_age, future_tolerance) {
        return Some(e);
    }
    if stock {
        let current = (now / 60.).floor() as i64 + 480;
        let quoted = q.timestamp.div_euclid(60_000) + 480;
        if current.div_euclid(1440) != quoted.div_euclid(1440) {
            return Some("行情不属于当前交易日");
        }
        let phase = china_stock::phase(current.rem_euclid(1440) as u16);
        if china_stock::is_auction(phase)
            && china_stock::phase(quoted.rem_euclid(1440) as u16) != phase
        {
            return Some("行情不属于当前竞价阶段");
        }
    }
    if purpose == "sizing" {
        let price = if stock {
            q.stock_reference_price()
        } else {
            q.row.1
        };
        return (!price.is_finite() || price <= 0.).then_some("参考价格无效");
    }
    (!q.book_valid()).then_some("缺少真实盘口")
}

#[cfg_attr(feature = "python", pyfunction)]
#[cfg_attr(feature="python", pyo3(signature=(price, *, tick, lower, upper)))]
pub(in crate::runtime) fn price_in_bounds(price: f64, tick: f64, lower: f64, upper: f64) -> bool {
    if ![price, tick, lower, upper].into_iter().all(f64::is_finite)
        || tick <= 0.
        || lower <= 0.
        || !(lower..=upper).contains(&price)
    {
        return false;
    }
    let units = price / tick;
    (units - units.round()).abs() <= 1e-7
}

fn freshness(q: &PyPrice, now: f64, day: &str, max_age: f64) -> Issue {
    if q.trading_day != day {
        return Some("trading_day_mismatch");
    }
    if !q.received_at.is_finite() {
        return Some("invalid_receive_time");
    }
    if quote_time_error(q.timestamp, now, max_age, FUTURE).is_some() {
        return Some("stale_exchange_time");
    }
    (q.received_at <= 0. || !(0. ..=max_age).contains(&(now - q.received_at)))
        .then_some("stale_receive_time")
}

#[cfg_attr(feature = "python", pyfunction)]
fn valuation_quote_error(quote: Option<&PyPrice>) -> Issue {
    let Some(q) = quote else {
        return Some("missing_quote");
    };
    (!q.row.1.is_finite() || q.row.1 <= 0.).then_some("invalid_last_price")
}

#[cfg_attr(feature = "python", pyfunction)]
#[cfg_attr(feature="python", pyo3(signature=(quote, *, now, trading_day, max_age)))]
fn fresh_valuation_quote_error(
    quote: Option<&PyPrice>,
    now: f64,
    trading_day: &str,
    max_age: f64,
) -> Issue {
    valuation_quote_error(quote).or_else(|| freshness(quote?, now, trading_day, max_age))
}

#[cfg_attr(feature = "python", pyfunction)]
#[cfg_attr(feature="python", pyo3(signature=(quote, *, now, trading_day, max_age, tick)))]
fn ctp_quote_error(
    quote: Option<&PyPrice>,
    now: f64,
    trading_day: &str,
    max_age: f64,
    tick: f64,
) -> Issue {
    let Some(q) = quote else {
        return Some("missing_quote");
    };
    if let Some(e) = freshness(q, now, trading_day, max_age) {
        return Some(e);
    }
    if !q.book_valid() {
        return Some("missing_two_sided_book");
    }
    let (lower, upper) = (q.lower_limit_price, q.upper_limit_price);
    if ![lower, upper, tick].into_iter().all(f64::is_finite) {
        return Some("invalid_price_limits");
    }
    if lower <= 0. || lower > upper || tick <= 0. {
        return Some("missing_price_limits_or_tick");
    }
    [q.row.1, q.row.2[0].0, q.row.3[0].0]
        .into_iter()
        .any(|p| !price_in_bounds(p, tick, lower, upper))
        .then_some("invalid_book_price")
}

#[cfg_attr(feature = "python", pyfunction)]
#[cfg_attr(feature="python", pyo3(signature=(quote, *, now, trading_day, purpose)))]
fn ctp_market_data_error(
    quote: Option<&PyPrice>,
    now: f64,
    trading_day: &str,
    purpose: &str,
) -> Issue {
    let issue = if purpose == "sizing" {
        fresh_valuation_quote_error(quote, now, trading_day, MAX_AGE)
    } else {
        ctp_quote_error(
            quote,
            now,
            trading_day,
            MAX_AGE,
            quote.and_then(|q| q.price_tick).unwrap_or(0.),
        )
    };
    Some(match issue? {
        "missing_quote" => "行情未就绪",
        "trading_day_mismatch" => "行情交易日不匹配",
        "invalid_receive_time" => "行情接收时间无效",
        "stale_exchange_time" => "交易所行情时间过期或超前",
        "stale_receive_time" => "行情接收时间过期或超前",
        "missing_two_sided_book" => "缺少有效双边盘口",
        "invalid_price_limits" => "涨跌停或最小变价单位无效",
        "missing_price_limits_or_tick" => "缺少涨跌停或最小变价单位",
        "invalid_book_price" => "盘口价格无效",
        "invalid_last_price" => "参考价格无效",
        _ => "行情校验未通过",
    })
}

pub(in crate::runtime) struct Validation {
    pub stock: bool,
    now: f64,
    future: f64,
    trading_day: Option<String>,
    disconnected: bool,
}

impl Validation {
    pub(in crate::runtime) fn new(account: &Account) -> Self {
        Self {
            stock: account.market_schedule == MarketSchedule::CnStock,
            now: account.clock.time_us() as f64 / 1e6,
            future: FUTURE,
            trading_day: (account.descriptor()["settlement_queries"] == true)
                .then(|| account.ledger.lock().current_trading_day().to_owned()),
            disconnected: account.market_schedule == MarketSchedule::CnStock
                && account.market_status().ok().flatten().as_deref() == Some("disconnected"),
        }
    }
    pub(in crate::runtime) fn error(
        &self,
        symbol: &str,
        quote: Option<&PyPrice>,
        purpose: &str,
    ) -> Issue {
        if quote.is_some_and(|q| q.row.0 != symbol) {
            return Some("行情品种不匹配");
        }
        if let Some(day) = &self.trading_day {
            return ctp_market_data_error(quote, self.now, day, purpose);
        }
        if self.disconnected {
            return Some("掘金行情通道已断开");
        }
        market_data_error(quote, self.now, MAX_AGE, purpose, self.stock, self.future)
    }
}

#[cfg(feature = "python")]
pub(in crate::runtime) fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_function(wrap_pyfunction!(quote_time_error, m)?)?;
    m.add_function(wrap_pyfunction!(market_data_error, m)?)?;
    m.add_function(wrap_pyfunction!(price_in_bounds, m)?)?;
    m.add_function(wrap_pyfunction!(valuation_quote_error, m)?)?;
    m.add_function(wrap_pyfunction!(fresh_valuation_quote_error, m)?)?;
    m.add_function(wrap_pyfunction!(ctp_quote_error, m)?)?;
    m.add_function(wrap_pyfunction!(ctp_market_data_error, m)?)?;
    Ok(())
}
