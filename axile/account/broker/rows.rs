//! Copy all borrowed fields at the ABI boundary. No vendor buffer escapes a callback.
use super::*;
use crate::runtime::{clock, price::PriceData};
use axile_accounting::{activity as a, calendar, china_futures};
use chrono::{FixedOffset, NaiveDate, NaiveTime, TimeZone, Timelike};

pub(super) fn wallet_balance(r: &AxWalletBalance) -> Result<(String, f64)> {
    if r.asset.len == 0 || !r.balance.is_finite() {
        return Err(Error::invalid("钱包资产或余额无效"));
    }
    Ok((text(&r.asset)?.to_owned(), r.balance))
}

pub(super) fn wallet_position(r: &AxWalletPosition) -> Result<axile_accounting::WalletRow> {
    if r.symbol.len == 0 || r.quote_asset.len == 0 || !r.amount.is_finite() {
        return Err(Error::invalid("钱包合约、计价资产或数量无效"));
    }
    let side = match u32::from(r.side) {
        AX_WALLET_NET => None,
        AX_WALLET_LONG => Some(true),
        AX_WALLET_SHORT => Some(false),
        _ => return Err(Error::invalid("钱包持仓方向无效")),
    };
    let entry = match r.has_entry_price {
        0 => None,
        1 if r.entry_price.is_finite() && r.entry_price > 0. => Some(r.entry_price),
        _ => return Err(Error::invalid("钱包持仓成本无效")),
    };
    Ok((
        text(&r.symbol)?.to_owned(),
        side,
        r.amount,
        entry,
        text(&r.quote_asset)?.to_owned(),
    ))
}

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

pub(super) fn identity(value: &AxIdentity) -> Result<Option<a::NativeIdentity>> {
    let fields = unsafe { slice(value.fields, value.count)? };
    if value.fields.is_null() {
        return Ok(None);
    }
    let mut map = a::NativeIdentity::with_capacity(fields.len());
    for field in fields {
        let key = text(&field.key)?.to_owned();
        if map.insert(key, text(&field.value)?.to_owned()).is_some() {
            return Err(Error::invalid("委托身份字段重复"));
        }
    }
    Ok(Some(map))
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
        "UNKNOWN" => a::UNKNOWN_ORDER_TYPE,
        _ => return Err(Error::invalid("委托类型无效")),
    };
    // Python 接口沿既有键值通道附带展示字段，不能把这些字段用于撤单。
    let mut native_identity = identity(&r.identity)?;
    let mut display_fields = std::collections::BTreeMap::new();
    if let Some(map) = native_identity.as_mut() {
        for key in [
            "native_order_type",
            "filled_amount",
            "order_business",
            "time_condition",
            "volume_condition",
            "ord_rej_reason",
        ] {
            if let Some(value) = map.remove(&format!("display.{key}")) {
                display_fields.insert(key.to_owned(), value);
            }
        }
        if map.is_empty() && !display_fields.is_empty() {
            native_identity = None;
        }
    }
    let info = a::OrderInfo {
        direction: side(&r.direction)?,
        order_type: order_type.into(),
        volume: r.volume,
        price: r.price,
        avg_price: r.avg_price,
        created: optional(&r.create_time)?.unwrap_or_else(|| clock.now()),
        updated: optional(&r.update_time)?.unwrap_or_else(|| clock.now()),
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
        native_identity,
        display_fields,
        ..Default::default()
    };
    Ok(OrderRow {
        key: (text(&r.symbol)?.into(), text(&r.order_id)?.into()),
        info,
        status: status.into(),
        filled: r.filled_volume,
    })
}

// 历史补录和实时回报都用柜台时间，不能用查询时刻补齐。
fn trade_time(r: &AxTrade, symbol: &str, day: &str, exchange: &str) -> Result<String> {
    let time = text(&r.trade_time)?;
    let us =
        axile_storage::parse_time_us(time).map_err(|_| Error::invalid("柜台成交时间缺失或无效"))?;
    if r.timestamp_ms > 0 || day.is_empty() {
        return Ok(time.into());
    }
    let at = clock::local(us);
    if (3..17).contains(&at.hour()) || at.format("%Y%m%d").to_string() != day {
        return Ok(time.into());
    }
    let Some(product) = china_futures::scope(symbol).filter(|p| p.0 == exchange) else {
        return Ok(time.into());
    };
    let date = session_date(product, at.date_naive(), at.time(), None)
        .map_err(|e| Error::invalid(format!("{symbol} 夜盘成交日期无法还原: {e}")))?;
    Ok(clock::iso(at + (date - at.date_naive())))
}

pub(super) fn trade(r: &AxTrade, maker: AxTradeMakerV1) -> Result<Fill> {
    let id = text(&r.trade_id)?.trim();
    if r.symbol.len == 0
        || id.is_empty()
        || !r.price.is_finite()
        || r.price <= 0.
        || !r.volume.is_finite()
        || r.volume <= 0.
        || !r.commission.is_finite()
        || (r.has_realized_pnl != 0 && !r.realized_pnl.is_finite())
        || !r.unit.is_finite()
        || r.unit < 0.
    {
        return Err(Error::invalid("成交身份、价格或数量无效"));
    }
    let symbol = text(&r.symbol)?;
    let day = text(&r.trading_day)?;
    let exchange = text(&r.exchange_id)?;
    let time = trade_time(r, symbol, day, exchange)?;
    let info = a::TradeInfo {
        native_symbol: text(&r.native_symbol)?.into(),
        account_id: optional(&r.account_id)?,
        weak_identity: r.weak_identity != 0,
        direction: side(&r.direction)?,
        offset: text(&r.offset)?.into(),
        position_side: text(&r.position_side)?.into(),
        timestamp: (r.timestamp_ms > 0).then_some(r.timestamp_ms),
        client_order_id: text(&r.client_order_id)?.into(),
        // 此时仍在原插件的同步回调内，r 是插件借出的原始行。
        is_maker: match maker.map(|read| unsafe { read(r) }) {
            Some(1) => Some(true),
            Some(0) => Some(false),
            _ => None,
        },
        quote_asset: text(&r.quote_asset)?.into(),
        realized_pnl: (r.has_realized_pnl != 0).then_some(r.realized_pnl),
        commission: (r.has_commission != 0).then_some(r.commission),
        commission_asset: text(&r.commission_asset)?.into(),
        hedge_flag: text(&r.hedge_flag)?.into(),
        offset_flag: text(&r.offset_flag)?.into(),
        order_sys_id: text(&r.exchange_order_id)?.into(),
        exchange_order_id: text(&r.exchange_order_id)?.into(),
        ..Default::default()
    };
    let row = (
        (symbol.into(), day.into(), exchange.into(), id.into()),
        (
            text(&r.order_id)?.into(),
            time,
            r.volume,
            r.price,
            r.volume * r.price,
        ),
        info,
    );
    Ok(Fill {
        row,
        unit: (r.unit > 0.).then_some(r.unit),
    })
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
    if r.timestamp_ms > 0 {
        q.timestamp = r.timestamp_ms;
        q.update_time = chrono::DateTime::from_timestamp_millis(q.timestamp)
            .ok_or_else(|| Error::invalid("行情时间无效"))?
            .to_rfc3339();
    } else if r.action_day.len != 0 || r.update_time.len != 0 {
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

// 柜台把自然日填成交易日时，按交易所的夜盘时段还原。成交和行情共用同一套日历。
fn session_date(
    (venue, _, windows): china_futures::Product,
    date: NaiveDate,
    time: NaiveTime,
    quote_day: Option<&mut String>,
) -> std::result::Result<NaiveDate, &'static str> {
    let mut minute = (time.hour() * 60 + time.minute()) as u16;
    if venue == "DCE" && minute == 1259 {
        minute = 1260; // 20:59 撮合行情归入夜盘，保留实际时间。
    }
    let Some(&(start, _)) = windows.iter().find(|&&(start, end)| {
        start >= 1020
            && (axile_accounting::engine::session_end(start, end, minute).is_some()
                || (venue == "DCE" && minute == end && time.second() == 0))
    }) else {
        return Ok(date);
    };
    // 郑商所夜盘的行情交易日字段可能是自然日。
    if venue == "CZCE" && minute >= start {
        if let Some(day) = quote_day {
            let (next, open) = calendar::night_session(date);
            *day = if open == Some(true) {
                next.format("%Y%m%d").to_string()
            } else {
                String::new()
            };
            return Ok(date);
        }
    }
    if calendar::is_trading_day(date) != Some(true) {
        return Err("calendar_unavailable");
    }
    let previous = calendar::previous_trading_day(date).ok_or("calendar_unavailable")?;
    if !calendar::regular_night(previous, date) {
        return Err("non_regular_night_transition");
    }
    if minute < start {
        previous.succ_opt().ok_or("calendar_unavailable")
    } else {
        Ok(previous)
    }
}

fn futures_time(q: &mut PriceData) -> std::result::Result<(), &'static str> {
    let mut date =
        NaiveDate::parse_from_str(&q.event_date, "%Y%m%d").map_err(|_| "invalid_native_time")?;
    let time =
        NaiveTime::parse_from_str(&q.event_clock, "%H:%M:%S").map_err(|_| "invalid_native_time")?;
    if !(0..1000).contains(&q.event_millisec) {
        return Err("invalid_native_time");
    }
    q.event_time_status = "native".into();
    if q.event_date == q.trading_day && !(3..17).contains(&time.hour()) {
        let product = china_futures::scope(&q.row.0).ok_or("missing_product_sessions")?;
        let actual = session_date(product, date, time, Some(&mut q.trading_day))?;
        if actual != date {
            date = actual;
            q.event_time_status = "normalized".into();
            q.event_time_reason = "action_day_is_trading_day".into();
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
