//! Copy all borrowed fields at the ABI boundary. No vendor buffer escapes a callback.
use super::*;
use crate::runtime::{clock, price::PriceData};
use axile_accounting::{activity as a, calendar, china_futures};
use chrono::{FixedOffset, NaiveDate, NaiveTime, TimeZone, Timelike};

fn optional(s: &S) -> Result<Option<String>> {
    let v = text(s)?;
    Ok((!v.is_empty()).then(|| v.into()))
}

fn side(s: &S) -> Result<String> {
    match text(s)? {
        "BUY" => Ok(a::BUY.into()),
        "SELL" => Ok(a::SELL.into()),
        _ => Err(Error::invalid("无效买卖方向")),
    }
}

pub(super) fn order(r: &AxOrder, clock: &Clock) -> Result<OrderRow> {
    let status = match text(&r.status)? {
        "SUBMITTED" => a::SUBMITTED,
        "PENDING" => a::PENDING,
        "PARTIALLY_FILLED" => a::PARTIALLY_FILLED,
        "FILLED" => a::FILLED,
        "CANCELED" => a::CANCELED,
        "REJECTED" => a::REJECTED,
        "EXPIRED" => a::EXPIRED,
        "UNKNOWN" => a::UNKNOWN,
        _ => return Err(Error::invalid("未知委托状态")),
    };
    if r.symbol.len == 0
        || r.order_id.len == 0
        || !r.volume.is_finite()
        || r.volume <= 0.
        || !(0.0..=r.volume).contains(&r.filled_volume)
        || !r.price.is_finite()
        || !r.avg_price.is_finite()
    {
        return Err(Error::invalid("委托身份、价格或数量无效"));
    }
    let order_type = match text(&r.order_type)? {
        "LIMIT" => a::LIMIT_ORDER,
        "MARKET" => a::MARKET_ORDER,
        _ => return Err(Error::invalid("委托类型无效")),
    };
    let info = a::OrderInfo {
        native_symbol: text(&r.native_symbol)?.into(),
        last_msg: text(&r.message)?.into(),
        account_id: optional(&r.account_id)?,
        trading_day: text(&r.trading_day)?.into(),
        exchange_id: text(&r.exchange_id)?.into(),
        offset: text(&r.offset)?.into(),
        position_side: text(&r.position_side)?.into(),
        client_order_id: text(&r.client_order_id)?.into(),
        exchange_time: optional(&r.exchange_time)?,
        exchange_order_id: text(&r.exchange_order_id)?.into(),
        native_identity: optional(&r.identity)?
            .map(|s| serde_json::from_str(&s))
            .transpose()?,
        ..Default::default()
    };
    Ok((
        (text(&r.symbol)?.into(), text(&r.order_id)?.into()),
        (
            side(&r.direction)?,
            order_type.into(),
            r.volume,
            r.price,
            status.into(),
            r.filled_volume,
            r.avg_price,
            optional(&r.create_time)?.unwrap_or_else(|| clock.now()),
            optional(&r.update_time)?.unwrap_or_else(|| clock.now()),
        ),
        info,
        text(&r.raw)?.into(),
    ))
}

pub(super) fn trade(r: &AxTrade, clock: &Clock) -> Result<TradeRow> {
    if r.symbol.len == 0
        || r.trade_id.len == 0
        || !r.price.is_finite()
        || r.price <= 0.
        || !r.volume.is_finite()
        || r.volume <= 0.
        || !r.commission.is_finite()
    {
        return Err(Error::invalid("成交身份、价格或数量无效"));
    }
    let info = a::TradeInfo {
        native_symbol: text(&r.native_symbol)?.into(),
        account_id: optional(&r.account_id)?,
        weak_identity: r.weak_identity != 0,
        direction: side(&r.direction)?,
        offset: text(&r.offset)?.into(),
        position_side: text(&r.position_side)?.into(),
        timestamp: (r.timestamp_ms > 0).then_some(r.timestamp_ms),
        client_order_id: text(&r.client_order_id)?.into(),
        commission: (r.has_commission != 0).then_some(r.commission),
        commission_asset: text(&r.commission_asset)?.into(),
        hedge_flag: text(&r.hedge_flag)?.into(),
        offset_flag: text(&r.offset_flag)?.into(),
        order_sys_id: text(&r.exchange_order_id)?.into(),
        exchange_order_id: text(&r.exchange_order_id)?.into(),
        ..Default::default()
    };
    Ok((
        (
            text(&r.symbol)?.into(),
            text(&r.trading_day)?.into(),
            text(&r.exchange_id)?.into(),
            text(&r.trade_id)?.into(),
        ),
        (
            text(&r.order_id)?.into(),
            optional(&r.trade_time)?.unwrap_or_else(|| clock.now()),
            r.volume,
            r.price,
            r.volume * r.price,
        ),
        info,
        text(&r.raw)?.into(),
    ))
}

unsafe fn levels(items: *const AxLevel, n: usize) -> Result<Vec<(f64, f64)>> {
    slice(items, n)?
        .iter()
        .map(|r| {
            if r.price.is_finite() && r.price > 0. && r.volume.is_finite() && r.volume >= 0. {
                Ok((r.price, r.volume))
            } else {
                Err(Error::invalid("行情档位无效"))
            }
        })
        .collect()
}

pub(super) unsafe fn quote(r: &AxQuote, clock: &Clock) -> Result<PriceData> {
    if r.symbol.len == 0 || !r.last_price.is_finite() || !r.volume.is_finite() {
        return Err(Error::invalid("报价缺少合约或价量无效"));
    }
    let mut q = PriceData {
        row: Arc::new((
            text(&r.symbol)?.into(),
            r.last_price,
            levels(r.bids, r.bid_count)?,
            levels(r.asks, r.ask_count)?,
            r.volume,
            r.turnover,
        )),
        source: text(&r.source)?.into(),
        time_basis: text(&r.time_basis)?.into(),
        price_basis: text(&r.price_basis)?.into(),
        received_at: clock.time_us() as f64 / 1e6,
        exchange_id: text(&r.exchange_id)?.into(),
        trading_day: text(&r.trading_day)?.into(),
        volume_known: r.volume_unknown == 0,
        volume_is_cumulative: r.cumulative != 0,
        native_symbol: text(&r.native_symbol)?.into(),
        valid_until_us: (r.valid_until_us > 0).then_some(r.valid_until_us),
        last_trade_price: (r.last_trade_price > 0.).then_some(r.last_trade_price),
        mark_price: (r.mark_price > 0.).then_some(r.mark_price),
        quote_to_base_rate: (r.quote_to_base_rate > 0.).then_some(r.quote_to_base_rate),
        upper_limit_price: r.upper_limit,
        lower_limit_price: r.lower_limit,
        pre_settlement_price: (r.pre_settlement > 0.).then_some(r.pre_settlement),
        volume_multiple: (r.volume_multiple > 0.).then_some(r.volume_multiple),
        price_tick: (r.price_tick > 0.).then_some(r.price_tick),
        ..Default::default()
    };
    if r.timestamp_ms > 0 || r.action_day.len == 0 {
        q.timestamp = r.timestamp_ms;
        q.update_time = chrono::DateTime::from_timestamp_millis(q.timestamp)
            .ok_or_else(|| Error::invalid("行情时间无效"))?
            .to_rfc3339();
    } else {
        q.volume_is_cumulative = true;
        q.raw_trading_day = q.trading_day.clone();
        q.event_date = text(&r.action_day)?.into();
        q.event_clock = text(&r.update_time)?.into();
        q.event_millisec = r.millisec.into();
        q.event_time_source = "exchange".into();
        if let Err(reason) = futures_time(&mut q) {
            q.event_time_status = "unknown".into();
            q.event_time_reason = reason.into();
        }
    }
    Ok(q)
}

// 夜盘以交易所日期和交易日历还原，不用本机日期补齐。
fn futures_time(q: &mut PriceData) -> std::result::Result<(), &'static str> {
    let mut date =
        NaiveDate::parse_from_str(&q.event_date, "%Y%m%d").map_err(|_| "invalid_native_time")?;
    let time =
        NaiveTime::parse_from_str(&q.event_clock, "%H:%M:%S").map_err(|_| "invalid_native_time")?;
    if !(0..1000).contains(&q.event_millisec) {
        return Err("invalid_native_time");
    }
    let minute = (time.hour() * 60 + time.minute()) as u16;
    q.event_time_status = "native".into();
    if q.event_date == q.trading_day && !(180..1020).contains(&minute) {
        let (venue, _, windows) =
            china_futures::scope(&q.row.0).ok_or("missing_product_sessions")?;
        let minute = if venue == "DCE" && minute == 1259 {
            1260
        } else {
            minute
        };
        if let Some(&(start, _)) = windows.iter().find(|&&(a, b)| {
            a >= 1020
                && (minute >= a
                    || (a > b && minute < b)
                    || (venue == "DCE" && minute == b && time.second() == 0))
                && (a > b || minute < b || (venue == "DCE" && minute == b && time.second() == 0))
        }) {
            if venue == "CZCE" && minute >= 1020 {
                let (next, open) = calendar::night_session(date);
                q.trading_day = if open == Some(true) {
                    next.format("%Y%m%d").to_string()
                } else {
                    String::new()
                };
            } else {
                if calendar::is_trading_day(date) != Some(true) {
                    return Err("calendar_unavailable");
                }
                let previous =
                    calendar::previous_trading_day(date).ok_or("calendar_unavailable")?;
                if calendar::night_session(previous).1 != Some(true) {
                    return Err("non_regular_night_transition");
                }
                let actual = if minute < start {
                    previous.succ_opt().ok_or("calendar_unavailable")?
                } else {
                    previous
                };
                if actual != date {
                    date = actual;
                    q.event_time_status = "normalized".into();
                    q.event_time_reason = "action_day_is_trading_day".into();
                }
            }
        }
    }
    let at = FixedOffset::east_opt(28800)
        .unwrap()
        .from_local_datetime(&date.and_time(time))
        .single()
        .ok_or("invalid_native_time")?
        + chrono::Duration::milliseconds(q.event_millisec);
    q.normalized_date = date.to_string();
    q.timestamp = at.timestamp_millis();
    q.update_time = clock::iso(at);
    Ok(())
}

// 大商所夜盘收盘快照如果落到周一夜间，会阻塞整个日盘的持仓估值。
#[test]
fn dce_night_close_precedes_monday_quotes() {
    let mut q = PriceData {
        row: Arc::new(("c2705".into(), 0., vec![], vec![], 0., 0.)),
        trading_day: "20261221".into(),
        event_date: "20261221".into(),
        event_clock: "23:00:00".into(),
        event_millisec: 30,
        ..Default::default()
    };
    futures_time(&mut q).unwrap();
    assert_eq!(
        q.timestamp,
        chrono::DateTime::parse_from_rfc3339("2026-12-18T23:00:00.030+08:00")
            .unwrap()
            .timestamp_millis()
    );
}
