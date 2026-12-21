//! Axile SQLite business operations and consistent analysis queries.

pub(crate) mod accounts;
pub(crate) mod algorithm_discovery;
pub(crate) mod analysis;
pub(crate) mod analysis_ops;
pub mod analysis_queue;
pub(crate) mod asset_ops;
pub mod assets;
pub(crate) mod audit_ops;
mod browser_feed;
pub(crate) mod business_detail;
pub(crate) mod business_facts_ops;
pub use business_facts_ops::result_trades::{
    conversion_reference, start_trade_writer, TradeSender,
};
pub mod calendar;
pub(crate) mod cash_flows;
pub(crate) mod connection_state;
mod contributions;
pub(crate) mod control_audit;
pub(crate) mod control_monitor;
pub(crate) mod control_policy;
#[cfg(feature = "python")]
mod control_policy_python;
pub(crate) mod control_store;
#[cfg(feature = "python")]
mod quota_mirror;
pub use control_monitor::{effective_window, quota_rules};
#[cfg(feature = "python")]
pub use control_policy_python::input as control_input;
pub use control_store::{flush_records, load_baseline};
#[cfg(feature = "python")]
pub use quota_mirror::{QuotaMessage, QuotaMirror};
pub(crate) mod cost_summary;
mod ctp_fees;
mod ctp_settlement;
mod ctp_statements;
pub(crate) mod database_probe;
pub mod error;
pub(crate) mod evidence_ops;
#[cfg(feature = "python")]
mod evidence_zip;
pub(crate) mod execution_ops;
pub use execution_ops::stage_execution;
pub use json_codec::number_value;
#[cfg(feature = "python")]
mod changes;
#[cfg(feature = "python")]
pub use changes::set_listener;
#[cfg(feature = "python")]
pub use control_monitor::{QuotaFrames, QuotaMonitor};
pub use connection_state::{connection_end,connection_recover};
pub use control_monitor::control_monitor_recover;
pub use receipts::{lock_account,recover_interrupted};
pub use schedule::{account_directory, resident_accounts};
pub(crate) mod execution_reads;
#[cfg(feature = "python")]
mod execution_replay_python;
#[cfg(feature = "python")]
mod execution_replay_raw_read;
pub(crate) mod execution_view;
pub mod executions;
pub(crate) mod fact_attempts;
pub(crate) mod fact_events;
pub(crate) mod fact_integrity;
pub(crate) mod fact_observation;
pub(crate) mod fact_positions;
pub(crate) mod fact_prices;
pub(crate) mod fact_sizing;
pub(crate) mod fact_ticks;
pub(crate) mod fact_trades;
pub(crate) mod fact_transactions;
pub mod instrument_catalog;
pub mod journal;
pub(crate) mod json_codec;
pub mod logging;
#[cfg(feature = "python")]
mod logging_python;
mod logging_rotation;
pub(crate) mod maintenance_ops;
pub(crate) mod migrations;
pub(crate) mod notification_context;
pub(crate) mod notifications;
pub mod performance;
pub(crate) mod portfolio_ops;
#[cfg(feature = "python")]
pub mod python;
pub(crate) mod receipts;
pub mod replay;
pub(crate) mod result_reader;
pub(crate) mod schedule;
pub(crate) mod storage_connection;
pub(crate) mod supplements;
pub mod symbols;
pub(crate) mod target_ops;
mod target_view;
pub(crate) mod time_check;
pub(crate) mod time_us;
pub use time_us::{parse as parse_time_us, utc_observation};
pub(crate) mod transfer_ops;
pub(crate) mod writer_scope;

use rusqlite::Connection;
use std::path::Path;

use crate::error::AnalysisError;

fn with_read_snapshot<T>(
    database: &Path,
    task: impl FnOnce(&Connection) -> Result<T, AnalysisError>,
) -> Result<T, AnalysisError> {
    with_read_snapshot_errors(database, task, ("DATABASE_CONFIG", "DATABASE_CLOSE"))
}

// Preserve each entrypoint's existing transaction error codes in one shared scope.
fn with_read_snapshot_errors<T>(
    database: &Path,
    task: impl FnOnce(&Connection) -> Result<T, AnalysisError>,
    (begin_error, close_error): (&str, &str),
) -> Result<T, AnalysisError> {
    // Read-only mode prevents accidental source writes, but deliberately avoids
    // immutable=1: live Python commits and WAL contents must remain visible.
    let connection = storage_connection::open_reader(database)?;
    connection
        .execute_batch("BEGIN DEFERRED;")
        .map_err(|error| AnalysisError::caused_by(begin_error, error))?;

    let result = task(&connection);

    // End the snapshot promptly; the lease discards a connection if cleanup fails.
    let closed = connection
        .execute_batch("ROLLBACK;")
        .map_err(|error| AnalysisError::caused_by(close_error, error));
    match result {
        Ok(value) => closed.map(|()| value),
        Err(error) => Err(error),
    }
}
