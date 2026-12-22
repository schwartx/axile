//! 交易所、品种预设和账户覆盖决定平仓顺序。
use crate::product_index::product_index;
use axile_accounting::futures::Policy;
#[cfg(feature = "python")]
use pyo3::prelude::*;

const YESTERDAY: &str = "yesterday_first";
const TODAY: &str = "today_first";

#[cfg(feature = "python")]
#[pyfunction]
fn futures_close_presets(compressed: bool) -> &'static [u8] {
    if compressed {
        include_bytes!(concat!(env!("OUT_DIR"), "/presets.json.zst"))
    } else {
        include_bytes!(concat!(env!("OUT_DIR"), "/presets.json"))
    }
}

#[cfg(feature = "python")]
#[pyfunction(signature = (symbol, exchange=""))]
fn contract_product(symbol: &str, exchange: &str) -> Option<(&'static str, &'static str)> {
    let prefix = axile_accounting::futures::contract_prefix(symbol)?;
    let (venue, code, _) = axile_accounting::china_futures::local_product(prefix, exchange)?;
    Some((venue, code))
}

#[cfg(feature = "python")]
#[pyfunction(signature = (symbol, exchange=""))]
fn native_contract(symbol: &str, exchange: &str) -> String {
    let prefix = axile_accounting::futures::contract_prefix(symbol).unwrap_or(symbol);
    match axile_accounting::china_futures::local_product(prefix, exchange) {
        Some((_, code, _)) => format!("{code}{}", &symbol[prefix.len()..]),
        None => symbol.to_owned(),
    }
}

#[cfg_attr(feature = "python", pyfunction)]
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

#[derive(serde::Deserialize)]
#[serde(default)]
pub(crate) struct FuturesClosePolicy {
    pub overrides: std::collections::HashMap<String, String>,
    pub fallback: String,
    pub avoid_close_today: Vec<String>,
}

impl Default for FuturesClosePolicy {
    fn default() -> Self {
        Self {
            overrides: Default::default(),
            fallback: YESTERDAY.into(),
            avoid_close_today: ["IC", "IF", "IH", "IM"].map(String::from).into(),
        }
    }
}

impl FuturesClosePolicy {
    pub fn resolve(&self, symbol: &str, exchange: &str) -> Policy {
        let product = futures_product(symbol);
        let priority = product.as_deref().and_then(|code| {
            self.overrides
                .get(code)
                .map(String::as_str)
                .or_else(|| futures_close_priority(code))
        });
        let today_first = match priority.unwrap_or(&self.fallback) {
            TODAY => Some(true),
            YESTERDAY => Some(false),
            _ => None,
        };
        let split = include_str!(concat!(env!("OUT_DIR"), "/exchanges.txt"))
            .split(',')
            .any(|name| name == exchange);
        Policy {
            split,
            protect: product
                .as_ref()
                .is_some_and(|p| self.avoid_close_today.contains(p)),
            today_first,
        }
    }
}

#[test]
fn close_policy_snapshot() {
    let defaults: FuturesClosePolicy = serde_json::from_str("{}").unwrap();
    for symbol in ["IF2609", "IH2609", "IC2609", "IM2609"] {
        assert!(defaults.resolve(symbol, "CFFEX").protect);
    }
    let custom: FuturesClosePolicy =
        serde_json::from_str(r#"{"overrides":{"IF":"today_first"},"avoid_close_today":[]}"#)
            .unwrap();
    let rules = custom.resolve("IF2609", "CFFEX");
    assert!(!rules.protect);
    assert_eq!(rules.today_first, Some(true));
    assert_eq!(custom.resolve("ZZZ2609", "").today_first, Some(false));
}

#[cfg(feature = "python")]
#[pyfunction]
fn product_sessions() -> Vec<axile_accounting::china_futures::Product> {
    axile_accounting::china_futures::products().collect()
}

#[cfg(feature = "python")]
pub fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_function(wrap_pyfunction!(futures_close_presets, m)?)?;
    m.add_function(wrap_pyfunction!(contract_product, m)?)?;
    m.add_function(wrap_pyfunction!(native_contract, m)?)?;
    m.add_function(wrap_pyfunction!(product_sessions, m)?)?;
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
