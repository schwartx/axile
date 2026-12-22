//! All pointers below are valid only during the synchronous C callback.
use super::*;
use crate::runtime::{
    ledger::{OrderData, TradeData},
    price::PriceData,
};
use axile_accounting::activity as a;

pub(super) fn order<T>(o: &OrderData, use_row: impl FnOnce(&AxOrder) -> T) -> PyResult<T> {
    let ((symbol, id), f, i, raw) = &o.row;
    let status = match f.4.as_str() {
        a::SUBMITTED => "SUBMITTED",
        a::PENDING => "PENDING",
        a::PARTIALLY_FILLED => "PARTIALLY_FILLED",
        a::FILLED => "FILLED",
        a::CANCELED => "CANCELED",
        a::REJECTED => "REJECTED",
        a::EXPIRED => "EXPIRED",
        a::UNKNOWN => "UNKNOWN",
        _ => return Err(PyValueError::new_err("未知委托状态")),
    };
    let identity = i
        .native_identity
        .as_ref()
        .map(|v| json!(v).to_string())
        .unwrap_or_default();
    Ok(use_row(&AxOrder {
        symbol: s(symbol),
        order_id: s(id),
        direction: s(&f.0),
        order_type: s(&f.1),
        volume: f.2,
        price: f.3,
        status: s(status),
        filled_volume: f.5,
        avg_price: f.6,
        create_time: s(&f.7),
        update_time: s(&f.8),
        exchange_time: s(i.exchange_time.as_deref().unwrap_or("")),
        offset: s(&i.offset),
        position_side: s(&i.position_side),
        client_order_id: s(&i.client_order_id),
        trading_day: s(&i.trading_day),
        exchange_id: s(&i.exchange_id),
        exchange_order_id: s(&i.exchange_order_id),
        identity: s(&identity),
        raw: s(raw.for_display()),
        native_symbol: s(&i.native_symbol),
        message: s(&i.last_msg),
        account_id: s(i.account_id.as_deref().unwrap_or("")),
    }))
}

pub(super) fn trade(t: &TradeData, unit: Option<f64>) -> AxTrade {
    let ((symbol, day, exchange, id), f, i, raw) = &t.row;
    AxTrade {
        symbol: s(symbol),
        order_id: s(&f.0),
        trade_id: s(id),
        direction: s(&i.direction),
        offset: s(&i.offset),
        trade_time: s(&f.1),
        volume: f.2,
        price: f.3,
        trading_day: s(day),
        exchange_id: s(exchange),
        exchange_order_id: s(&i.exchange_order_id),
        position_side: s(&i.position_side),
        client_order_id: s(&i.client_order_id),
        hedge_flag: s(&i.hedge_flag),
        offset_flag: s(&i.offset_flag),
        commission_asset: s(&i.commission_asset),
        commission: i.commission.unwrap_or_default(),
        has_commission: i.commission.is_some().into(),
        timestamp_ms: i.timestamp.unwrap_or_default(),
        quote_asset: AxStr::default(),
        raw: s(raw.for_display()),
        unit: unit.unwrap_or_default(),
        native_symbol: s(&i.native_symbol),
        weak_identity: i.weak_identity.into(),
        account_id: s(i.account_id.as_deref().unwrap_or("")),
    }
}

pub(super) fn quote<T>(q: &PriceData, use_row: impl FnOnce(&AxQuote) -> T) -> T {
    let (symbol, last, bids, asks, volume, turnover) = q.row.as_ref();
    let levels = |v: &[(f64, f64)]| {
        v.iter()
            .map(|&(price, volume)| AxLevel { price, volume })
            .collect::<Vec<_>>()
    };
    let bids = levels(bids);
    let asks = levels(asks);
    use_row(&AxQuote {
        symbol: s(symbol),
        last_price: *last,
        volume: *volume,
        turnover: *turnover,
        bids: bids.as_ptr(),
        bid_count: bids.len(),
        asks: asks.as_ptr(),
        ask_count: asks.len(),
        timestamp_ms: q.timestamp,
        lower_limit: q.lower_limit_price,
        upper_limit: q.upper_limit_price,
        pre_settlement: q.pre_settlement_price.unwrap_or_default(),
        exchange_id: s(&q.exchange_id),
        trading_day: s(&q.trading_day),
        native_symbol: s(&q.native_symbol),
        volume_multiple: q.volume_multiple.unwrap_or_default(),
        price_tick: q.price_tick.unwrap_or_default(),
        volume_unknown: (!q.volume_known).into(),
        cumulative: q.volume_is_cumulative.into(),
        valid_until_us: q.valid_until_us.unwrap_or_default(),
        mark_price: q.mark_price.unwrap_or_default(),
        last_trade_price: q.last_trade_price.unwrap_or_default(),
        quote_to_base_rate: q.quote_to_base_rate.unwrap_or_default(),
        source: s(&q.source),
        time_basis: s(&q.time_basis),
        price_basis: s(&q.price_basis),
        ..Default::default()
    })
}
