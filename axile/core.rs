//! Native account engine and dynamic broker loader.
#[path = "shared/trading/futures_close.rs"]
pub mod futures_close;
#[path = "brokers/gm/tick.rs"]
pub mod gm;
#[path = "shared/protocol/instrument.rs"]
pub mod instrument;
#[path = "shared/trading/product_index.rs"]
mod product_index;
pub mod pb {
    include!(concat!(env!("OUT_DIR"), "/axile.account.v1.rs"));
    // Watch 已过滤为对象，内部资产快照仍从账本读取原始文本。
    fn broker_fields<'de, D: serde::Deserializer<'de>>(
        d: D,
    ) -> Result<Option<axile_storage::quota::Field>, D::Error> {
        use serde::Deserialize;
        use serde_json::Value;
        Ok(Option::<Value>::deserialize(d)?.map(|value| {
            match value {
                Value::String(text) => {
                    serde_json::from_str::<Value>(&text).unwrap_or(Value::String(text))
                }
                other => other,
            }
            .into()
        }))
    }

    pub fn error_details(status: &tonic::Status) -> Option<serde_json::Value> {
        use prost::Message;
        let bytes = status
            .metadata()
            .get_bin("axile-error-bin")?
            .to_bytes()
            .ok()?;
        serde_json::to_value(axile_storage::quota::Field::decode(bytes).ok()?).ok()
    }

    pub fn runtime_access(method: &str) -> i32 {
        include!(concat!(env!("OUT_DIR"), "/runtime_access.rs"))
    }
}
#[path = "brokers/registry.rs"]
pub mod broker_registry;
#[path = "account/mod.rs"]
pub mod runtime;
