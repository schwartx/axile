//! Native raw-v2 account recording and read-only index snapshots.
mod capture;
pub use capture::CapturePolicy;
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
pub use read::{ReadBudget, ReplayIndex};
pub const METADATA_BYTES: usize = pages::METADATA_BYTES;
pub use rebuild::rebuild;
pub use recorder::{Drain, Recorder};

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

pub use common::{account_directory, child_file, failure, identifier, io_error, sync_directory};
pub use index::LAYOUT;
pub const INDEX_SCHEMA: &str = include_str!("raw.sql");
/// Import into the caller's transaction without publishing intermediate commits.
pub fn import_recording(
    db: &rusqlite::Connection,
    path: &std::path::Path,
    id: &str,
) -> ReplayResult<()> {
    identifier(id)?;
    rebuild::scan(db, path, id, false)
}
