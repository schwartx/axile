//! 天勤按交易所限定合约。郑商所回报按参考年份还原本地合约。
use crate::instrument::{catalog_now, FUTURES_EXCHANGES};
use pyo3::prelude::*;

#[pyfunction]
pub(crate) fn tq_to_axile(symbol: &str) -> String {
    let local = match symbol.split_once('.') {
        Some(("CZCE", local)) => local,
        Some((exchange, local)) if FUTURES_EXCHANGES.contains(&exchange) => return local.into(),
        Some(_) => return symbol.into(),
        None => symbol,
    };
    let n = local.bytes().take_while(u8::is_ascii_alphabetic).count();
    let rest = &local[n..];
    if n == 0
        || rest.bytes().take_while(u8::is_ascii_digit).count() != 4
        || !axile_accounting::china_futures::local_product(&local[..n], "CZCE")
            .is_some_and(|(_, p, _)| p == &local[..n])
    {
        return local.into();
    }
    let suffix = &rest[4..];
    if !suffix.is_empty()
        && !(suffix.starts_with(['C', 'P'])
            && suffix.len() > 1
            && suffix[1..].bytes().all(|b| b.is_ascii_digit()))
    {
        return local.into();
    }
    let year = chrono::Datelike::year(&catalog_now());
    let requested = 2000 + rest[..2].parse::<i32>().unwrap();
    if (2000 + requested % 10..2100)
        .step_by(10)
        .min_by_key(|v| (v - year).abs())
        != Some(requested)
    {
        return local.into();
    }
    format!("{}{}", &local[..n], &rest[1..])
}

/// 上期所、能源中心的普通平仓成交只冲减昨仓。
#[pyfunction]
pub(crate) fn tq_trade_fields<'a>(
    symbol: &str,
    exchange: &str,
    offset: &'a str,
) -> (String, &'a str) {
    let offset = match (exchange, offset) {
        ("SHFE" | "INE", "CLOSE") => "CLOSEYESTERDAY",
        _ => offset,
    };
    (tq_to_axile(symbol), offset)
}
