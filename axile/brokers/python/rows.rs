//! Use Python attributes across shared libraries. Two separate copies of
//! a PyO3 class do not share a Rust type identity.
use super::*;
use pyo3::sync::PyOnceLock;
use std::collections::HashMap;

// Each getter may allocate a fresh Python string. Hold it until emit returns.
fn strings<'a, 'py>(row: &'a Bound<'py, PyAny>) -> impl FnMut(&str) -> PyResult<AxStr> + 'a {
    let mut values = Vec::new();
    move |key| {
        let value = row.getattr(key)?;
        if value.is_none() {
            return Ok(AxStr::default());
        }
        let text = s(value.extract::<&str>()?);
        values.push(value);
        Ok(text)
    }
}

fn status(row: &Bound<'_, PyAny>) -> PyResult<&'static str> {
    static CODES: PyOnceLock<HashMap<String, &str>> = PyOnceLock::new();
    let py = row.py();
    let codes = CODES.get_or_try_init(py, || {
        let cls = py
            .import("axile.shared._native._trading")?
            .getattr("OrderStatus")?;
        [
            "SUBMITTED",
            "PENDING",
            "PARTIALLY_FILLED",
            "FILLED",
            "CANCELED",
            "REJECTED",
            "EXPIRED",
            "UNKNOWN",
        ]
        .into_iter()
        .map(|code| Ok((cls.getattr(code)?.extract()?, code)))
        .collect::<PyResult<_>>()
    })?;
    let value = row.getattr("status")?;
    codes
        .get(value.extract::<&str>()?)
        .copied()
        .ok_or_else(|| PyValueError::new_err("未知委托状态"))
}

pub(super) fn order(
    o: &Bound<'_, PyAny>,
    emit: impl FnOnce(&AxOrder) -> PyResult<()>,
) -> PyResult<()> {
    let mut field = strings(o);
    let identity = o
        .getattr("native_identity")?
        .extract::<Option<HashMap<String, String>>>()?;
    let fields = identity.as_ref().map(AxIdentity::fields);
    emit(&AxOrder {
        symbol: field("symbol")?,
        order_id: field("order_id")?,
        direction: field("direction")?,
        order_type: field("order_type")?,
        volume: o.getattr("volume")?.extract()?,
        price: o.getattr("price")?.extract()?,
        status: s(status(o)?),
        filled_volume: o.getattr("filled_volume")?.extract()?,
        avg_price: o.getattr("avg_price")?.extract()?,
        create_time: field("create_time")?,
        update_time: field("update_time")?,
        exchange_time: field("exchange_time")?,
        offset: field("offset")?,
        position_side: field("position_side")?,
        client_order_id: field("client_order_id")?,
        trading_day: field("trading_day")?,
        exchange_id: field("exchange_id")?,
        exchange_order_id: field("exchange_order_id")?,
        identity: AxIdentity::borrow(fields.as_deref()),
        native_symbol: field("native_symbol")?,
        message: field("last_msg")?,
        account_id: field("account_id")?,
    })
}

pub(super) fn trade(
    t: &Bound<'_, PyAny>,
    unit: Option<f64>,
    emit: impl FnOnce(&AxTrade) -> PyResult<()>,
) -> PyResult<()> {
    let mut field = strings(t);
    let fee = t.getattr("commission")?.extract::<Option<f64>>()?;
    let pnl = t.getattr("realized_pnl")?.extract::<Option<f64>>()?;
    // 实时回报显式传入的乘数优先，主动查询与回报共用逐笔乘数。
    let unit = match unit {
        Some(_) => unit,
        None => match t.getattr_opt("volume_multiple")? {
            Some(value) => value.extract::<Option<f64>>()?,
            None => None,
        },
    };
    emit(&AxTrade {
        symbol: field("symbol")?,
        order_id: field("order_id")?,
        trade_id: field("trade_id")?,
        direction: field("direction")?,
        offset: field("offset")?,
        trade_time: field("trade_time")?,
        volume: t.getattr("trade_volume")?.extract()?,
        price: t.getattr("trade_price")?.extract()?,
        trading_day: field("trading_day")?,
        exchange_id: field("exchange_id")?,
        exchange_order_id: field("exchange_order_id")?,
        position_side: field("position_side")?,
        client_order_id: field("client_order_id")?,
        hedge_flag: field("hedge_flag")?,
        offset_flag: field("offset_flag")?,
        commission_asset: field("commission_asset")?,
        realized_pnl: pnl.unwrap_or_default(),
        has_realized_pnl: pnl.is_some().into(),
        commission: fee.unwrap_or_default(),
        has_commission: fee.is_some().into(),
        timestamp_ms: t
            .getattr("timestamp")?
            .extract::<Option<i64>>()?
            .unwrap_or_default(),
        quote_asset: AxStr::default(),
        unit: unit.unwrap_or_default(),
        native_symbol: field("native_symbol")?,
        weak_identity: t.getattr("weak_identity")?.extract::<bool>()?.into(),
        account_id: field("account_id")?,
    })
}

pub(super) fn quote(
    q: &Bound<'_, PyAny>,
    emit: impl FnOnce(&AxQuote) -> PyResult<()>,
) -> PyResult<()> {
    let mut field = strings(q);
    let levels = |key: &str| -> PyResult<_> {
        let items = q.getattr(key)?.extract::<Vec<(f64, f64)>>()?;
        Ok(items
            .into_iter()
            .map(|(price, volume)| AxLevel { price, volume })
            .collect::<Vec<_>>())
    };
    let bids = levels("bids")?;
    let asks = levels("asks")?;
    let optional = |key: &str| -> PyResult<f64> {
        Ok(q.getattr(key)?
            .extract::<Option<f64>>()?
            .unwrap_or_default())
    };
    emit(&AxQuote {
        symbol: field("symbol")?,
        last_price: q.getattr("last_price")?.extract()?,
        volume: q.getattr("volume")?.extract()?,
        turnover: q.getattr("turnover")?.extract()?,
        bids: bids.as_ptr(),
        bid_count: bids.len(),
        asks: asks.as_ptr(),
        ask_count: asks.len(),
        timestamp_ms: q.getattr("timestamp")?.extract()?,
        lower_limit: q.getattr("lower_limit_price")?.extract()?,
        upper_limit: q.getattr("upper_limit_price")?.extract()?,
        pre_settlement: optional("pre_settlement_price")?,
        exchange_id: field("exchange_id")?,
        trading_day: field("trading_day")?,
        native_symbol: field("native_symbol")?,
        volume_multiple: optional("volume_multiple")?,
        price_tick: optional("price_tick")?,
        volume_unknown: (!q.getattr("volume_known")?.extract::<bool>()?).into(),
        cumulative: q.getattr("volume_is_cumulative")?.extract::<bool>()?.into(),
        valid_until_us: q
            .getattr("valid_until_us")?
            .extract::<Option<i64>>()?
            .unwrap_or_default(),
        mark_price: optional("mark_price")?,
        last_trade_price: optional("last_trade_price")?,
        quote_to_base_rate: optional("quote_to_base_rate")?,
        source: field("source")?,
        time_basis: field("time_basis")?,
        price_basis: field("price_basis")?,
        ..Default::default()
    })
}
