//! Native raw-v2 account recording and read-only index snapshots.
mod common;
mod index;
mod locations;
mod market;
mod pages;
mod queries;
mod raw;
mod read;
mod rebuild;

mod recorder;
pub use common::ReplayResult;
pub use raw::{RawWriter, EVENT_LIMIT};
pub use read::ReplayIndex;
pub use rebuild::rebuild;
pub use recorder::Recorder;

#[derive(Debug, serde::Serialize)]
pub struct ReplayError {
    pub code: String,
    pub error: String,
}
impl std::fmt::Display for ReplayError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.error)
    }
}
impl std::error::Error for ReplayError {}
