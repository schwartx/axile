//! 交易所、品种预设和账户覆盖决定平仓顺序。
use crate::product_index::product_index;
use pyo3::{exceptions::PyValueError, prelude::*, types::PyDict};

const YESTERDAY: &str = "yesterday_first";
const TODAY: &str = "today_first";

#[pyfunction]
fn futures_close_presets(compressed: bool) -> &'static [u8] {
    if compressed {
        include_bytes!(concat!(env!("OUT_DIR"), "/presets.json.zst"))
    } else {
        include_bytes!(concat!(env!("OUT_DIR"), "/presets.json"))
    }
}

#[pyfunction]
fn futures_product(symbol: &str) -> Option<String> {
    let local = symbol.rsplit('.').next()?;
    let split = local.bytes().position(|b| !b.is_ascii_alphabetic())?;
    let (code, month) = local.split_at(split);
    (!code.is_empty() && matches!(month.len(), 3 | 4) && month.bytes().all(|b| b.is_ascii_digit()))
        .then(|| code.to_ascii_uppercase())
}

fn futures_close_priority(product: &str) -> Option<&'static str> {
    let priorities = include_bytes!(concat!(env!("OUT_DIR"), "/priorities.bin"));
    match priorities[product_index(product)?] {
        b'Y' => Some(YESTERDAY),
        b'T' => Some(TODAY),
        _ => None,
    }
}

fn rule_priority(
    product: Option<&str>,
    overrides: &Bound<'_, PyDict>,
    fallback: String,
) -> PyResult<(String, &'static str)> {
    if let Some(code) = product {
        if let Some(priority) = overrides.get_item(code)? {
            return Ok((priority.extract()?, "override"));
        }
        if let Some(priority) = futures_close_priority(code) {
            return Ok((priority.into(), "preset"));
        }
    }
    Ok((fallback, "default"))
}

pub(crate) type CloseDecision = (
    Option<String>,
    String,
    &'static str,
    Vec<axile_accounting::futures::CloseLeg>,
);

pub(crate) fn plan_close(
    account: &axile_accounting::Account,
    symbol: &str,
    sell: bool,
    volume: f64,
    exchange: &str,
    overrides: &Bound<'_, PyDict>,
    fallback: String,
) -> PyResult<CloseDecision> {
    if !volume.is_finite() {
        return Err(PyValueError::new_err(format!(
            "{symbol}: 平仓量必须是有限数值"
        )));
    }
    let product = futures_product(symbol);
    let (priority, source) = rule_priority(product.as_deref(), overrides, fallback)?;
    if !matches!(priority.as_str(), YESTERDAY | TODAY) {
        return Err(PyValueError::new_err("无效的平仓顺序"));
    }
    let exchanges = include_str!(concat!(env!("OUT_DIR"), "/exchanges.txt"));
    if !exchanges.split(',').any(|name| name == exchange) {
        return Ok((product, priority, "exchange", vec![(volume, "close")]));
    }
    let plan = account
        .futures(symbol, Some(sell))
        .and_then(|p| p.split_close(sell, volume, priority == TODAY))
        .map_err(|error| PyValueError::new_err(format!("{symbol}: {error}")))?;
    let source = if product.is_some() {
        source
    } else {
        "exchange"
    };
    Ok((product, priority, source, plan))
}

pub fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_function(wrap_pyfunction!(futures_close_presets, m)?)?;
    m.add_function(wrap_pyfunction!(futures_product, m)?)?;
    m.add(
        "PRESET_VERSION",
        include_str!(concat!(env!("OUT_DIR"), "/version.txt")),
    )?;
    m.add(
        "PRESET_NOTICE",
        include_str!(concat!(env!("OUT_DIR"), "/notice.txt")),
    )?;
    Ok(())
}
