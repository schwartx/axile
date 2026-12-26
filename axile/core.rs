//! Native account engine and dynamic broker loader.
#[macro_use]
extern crate axile_trace;
use runtime::trace::trace_sink;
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
