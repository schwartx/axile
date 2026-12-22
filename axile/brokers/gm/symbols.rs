//! 掘金 SDK 使用交易所前缀，账户使用后缀。
#[cfg(feature = "python")]
use pyo3::{exceptions::PyValueError, prelude::*};

#[cfg(feature = "python")]
const EXCHANGES: [(&str, &str); 3] = [(".SH", "SHSE."), (".SZ", "SZSE."), (".BJ", "BJSE.")];

#[cfg(feature = "python")]
#[cfg_attr(feature = "python", pyfunction)]
pub(crate) fn to_gm(symbol: &str) -> PyResult<String> {
    EXCHANGES
        .iter()
        .find_map(|(suffix, prefix)| {
            symbol
                .strip_suffix(suffix)
                .map(|code| format!("{prefix}{code}"))
        })
        .ok_or_else(|| PyValueError::new_err(format!("GM 不支持该交易所: {symbol}")))
}

#[cfg(feature = "python")]
#[cfg_attr(feature = "python", pyfunction)]
pub(crate) fn gm_to_axile(symbol: &str) -> PyResult<String> {
    EXCHANGES
        .iter()
        .find_map(|(suffix, prefix)| {
            symbol
                .strip_prefix(prefix)
                .map(|code| format!("{code}{suffix}"))
        })
        .ok_or_else(|| PyValueError::new_err(format!("未知的 GM 交易所: {symbol}")))
}

/// 规划阶段使用已统一的账户代码。北交所沿用未指定价位的处理。
#[cfg_attr(feature = "python", pyfunction)]
pub(crate) fn gm_tick_size(symbol: &str) -> Option<f64> {
    let (code, exchange) = symbol.split_once('.')?;
    if !matches!(exchange, "SH" | "SZ") {
        return None;
    }
    let small = code.starts_with('5')
        || code.starts_with("12")
        || (exchange == "SZ" && (code.starts_with("158") || code.starts_with("159")));
    Some(if small { 0.001 } else { 0.01 })
}
