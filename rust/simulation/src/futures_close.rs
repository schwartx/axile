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

pub(crate) use axile_accounting::futures::CloseDecision;

pub(crate) fn plan_close(
    ledger: &axile_accounting::resident::Resident,
    symbol: &str,
    sell: bool,
    volume: f64,
    exchange: &str,
    overrides: &Bound<'_, PyDict>,
    fallback: String,
) -> PyResult<CloseDecision> {
    let product = futures_product(symbol);
    let custom = match product.as_ref() {
        Some(code) => overrides
            .get_item(code)?
            .map(|value| value.extract::<String>())
            .transpose()?,
        None => None,
    };
    let preset = product.as_deref().and_then(futures_close_priority);
    let split = include_str!(concat!(env!("OUT_DIR"), "/exchanges.txt"))
        .split(',')
        .any(|name| name == exchange);
    axile_accounting::futures::plan_close(
        ledger,
        symbol,
        sell,
        volume,
        split,
        product,
        (custom, preset, fallback),
    )
    .map_err(PyValueError::new_err)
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
