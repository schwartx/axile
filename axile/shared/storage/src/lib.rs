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
#[cfg(feature = "runtime")]
pub mod quota;
#[cfg(feature = "runtime")]
mod quota_mirror;
pub use control_policy::{is_cleanup_operation, operation_label, operations};
pub use control_monitor::effective_window;
#[cfg(feature = "runtime")]
pub use control_monitor::quota_rules;
#[cfg(feature = "python")]
pub use control_policy_python::{flow_input, input as control_input};
pub use control_store::{flush_records, load_baseline};
#[cfg(feature = "runtime")]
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
#[cfg(feature = "runtime")]
mod changes;
#[cfg(feature = "runtime")]
pub use changes::{listen_database,unlisten_database};
#[cfg(feature = "python")]
pub use control_monitor::{QuotaFrames, QuotaMonitor, QuotaSample};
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
#[cfg(feature = "runtime")]
pub mod account {
    pub use crate::changes::{listen_database, unlisten_database};
    pub use crate::control_policy::{parse_override,resolve,EffectiveAccountControlPolicy};
    pub use crate::accounts::{account_get, account_runtime_valid, account_update, last_execution,
        latest_cash_flow_change, latest_execution_event};
    pub use crate::analysis::{account_returns,manual_quotes::save as save_corrections,query as analysis_query};
    pub use crate::ctp_statements::operation as statements;
    pub use crate::analysis::settlement::save as settlement_fees;
    pub use crate::portfolio_ops::portfolio_query;

    pub fn target_view(path: &str, request: &serde_json::Value, aliases: &crate::target_view::Canonicalize<'_>) -> Result<serde_json::Value,crate::error::AnalysisError> {
        if request["snapshot_id"].is_null() {
            return crate::target_view::account(&serde_json::Value::Null, "", None);
        }
        crate::with_read_snapshot(std::path::Path::new(path), |connection|
            crate::target_ops::account_target_on(connection,request,Some(aliases)))
    }
    pub use crate::asset_ops::{asset_snapshot_latest, asset_snapshot_write};
    pub use crate::business_facts_ops::freeze_execution_input;
    pub use crate::cash_flows::operation as cash_flows;
    pub use crate::connection_state::{config_key, connection_begin, connection_observe};
    pub use crate::control_monitor::control_monitor_recover;
    pub use crate::execution_ops::persist_execution_state;
    pub use crate::execution_reads::{execution_read, order_execution_links};
    pub use crate::portfolio_ops::portfolio_operation;
    pub use crate::receipts::{accept, cancel, lookup, open, start};
    pub use crate::schedule::record_schedule_skip;
    pub use crate::supplements::{cancel_groups, create_group, fingerprint, recover_supplements};
    pub use crate::target_ops::target_operation;
}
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
