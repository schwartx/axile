//! 交易所、品种预设和账户覆盖决定平仓顺序。
use crate::product_index::product_index;
use axile_accounting::futures::Policy;

pub(crate) const LOCK_PRODUCTS: [&str; 4] = ["IF", "IH", "IC", "IM"];

pub fn capability() -> serde_json::Value {
    serde_json::json!({
        "modes": ["rules"], "preset_version": VERSION,
        "notice": NOTICE, "avoid_close_today_products": LOCK_PRODUCTS,
    })
}

const YESTERDAY: &str = "yesterday_first";
const TODAY: &str = "today_first";

pub fn futures_close_presets(compressed: bool) -> &'static [u8] {
    if compressed {
        include_bytes!(concat!(env!("OUT_DIR"), "/presets.json.zst"))
    } else {
        include_bytes!(concat!(env!("OUT_DIR"), "/presets.json"))
    }
}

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
            avoid_close_today: LOCK_PRODUCTS.map(String::from).into(),
        }
    }
}

pub(crate) fn split_positions(exchange: &str) -> bool {
    include_str!(concat!(env!("OUT_DIR"), "/exchanges.txt"))
        .split(',')
        .any(|name| name == exchange)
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
        Policy {
            split: split_positions(exchange),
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
    for symbol in ["IF2703", "IH2609", "IC2609", "IM2609"] {
        assert!(defaults.resolve(symbol, "CFFEX").protect);
    }
    let custom: FuturesClosePolicy =
        serde_json::from_str(r#"{"overrides":{"IF":"today_first"},"avoid_close_today":[]}"#)
            .unwrap();
    let rules = custom.resolve("IF2703", "CFFEX");
    assert!(!rules.protect);
    assert_eq!(rules.today_first, Some(true));
    assert_eq!(custom.resolve("ZZZ2609", "").today_first, Some(false));
}

pub const VERSION: &str = include_str!(concat!(env!("OUT_DIR"), "/version.txt"));
pub const NOTICE: &str = include_str!(concat!(env!("OUT_DIR"), "/notice.txt"));
