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
    pub fn runtime_access(method: &str) -> i32 {
        include!(concat!(env!("OUT_DIR"), "/runtime_access.rs"))
    }
}
#[path = "brokers/registry.rs"]
pub mod broker_registry;
#[path = "account/mod.rs"]
pub mod runtime;
