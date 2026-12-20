//! 交易所、品种预设和账户覆盖决定平仓顺序。
use crate::product_index::product_index;
use axile_accounting::futures::Policy;
use pyo3::prelude::*;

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
fn contract_prefix(symbol: &str) -> Option<&str> {
    axile_accounting::futures::contract_prefix(symbol)
}

#[pyfunction]
fn futures_product(symbol: &str) -> Option<String> {
    axile_accounting::futures::product(symbol)
}

fn futures_close_priority(product: &str) -> Option<&'static str> {
    let priorities = include_bytes!(concat!(env!("OUT_DIR"), "/priorities.bin"));
    match priorities[product_index(product)?] {
        b'Y' => Some(YESTERDAY),
        b'T' => Some(TODAY),
        _ => None,
    }
}

pub(crate) fn policy(
    symbol: &str,
    exchange: &str,
    overrides: &std::collections::HashMap<String, String>,
    fallback: String,
    avoid: &[String],
) -> Policy {
    let product = futures_product(symbol);
    let priority = product.as_deref().and_then(|code| {
        overrides
            .get(code)
            .map(String::as_str)
            .or_else(|| futures_close_priority(code))
    });
    let today_first = match priority.unwrap_or(&fallback) {
        TODAY => Some(true),
        YESTERDAY => Some(false),
        _ => None,
    };
    let split = include_str!(concat!(env!("OUT_DIR"), "/exchanges.txt"))
        .split(',')
        .any(|name| name == exchange);
    Policy {
        split,
        protect: product.as_ref().is_some_and(|p| avoid.contains(p)),
        today_first,
    }
}

pub fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_function(wrap_pyfunction!(futures_close_presets, m)?)?;
    m.add_function(wrap_pyfunction!(contract_prefix, m)?)?;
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
