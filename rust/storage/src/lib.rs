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
pub mod calendar;
pub(crate) mod cash_flows;
pub(crate) mod connection_state;
#[cfg(feature = "python")]
mod contract_follow;
mod contributions;
pub(crate) mod control_audit;
pub(crate) mod control_monitor;
pub(crate) mod control_policy;
#[cfg(feature = "python")]
mod control_policy_python;
pub(crate) mod control_store;
pub(crate) mod cost_summary;
mod ctp_fees;
mod ctp_settlement;
mod ctp_statements;
pub mod dashboard;
pub(crate) mod database_probe;
pub mod error;
pub(crate) mod evidence_ops;
#[cfg(feature = "python")]
mod evidence_zip;
pub(crate) mod execution_ops;
pub(crate) mod execution_reads;
pub(crate) mod execution_replay;
#[cfg(feature = "python")]
mod execution_replay_pages;
#[cfg(feature = "python")]
mod execution_replay_python;
mod execution_replay_raw;
mod execution_replay_raw_index;
mod execution_replay_raw_locations;
mod execution_replay_raw_market;
mod execution_replay_raw_queries;
#[cfg(feature = "python")]
mod execution_replay_raw_read;
mod execution_replay_raw_rebuild;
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
pub(crate) mod instrument_catalog;
pub(crate) mod intents;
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
pub mod replay;
pub(crate) mod result_reader;
pub(crate) mod runtime_sync;
#[cfg(feature = "python")]
mod signal_follow;
pub(crate) mod storage_connection;
pub mod submissions;
pub(crate) mod supplements;
pub mod symbols;
pub(crate) mod target_ops;
mod target_view;
pub(crate) mod time_check;
pub(crate) mod time_us;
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
