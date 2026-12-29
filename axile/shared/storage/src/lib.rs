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
pub use control_monitor::effective_window;
#[cfg(feature = "runtime")]
pub use control_monitor::quota_rules;
pub use control_policy::{is_cleanup_operation, operation_label, operations};
#[cfg(feature = "python")]
pub use control_policy_python::flow_input;
pub use control_store::{flush_records, load_baseline};
#[cfg(feature = "runtime")]
pub use quota_mirror::{QuotaMessage, QuotaMirror};
pub(crate) mod cost_summary;
mod ctp_fees;
mod ctp_settlement;
pub use ctp_settlement::trading_day as settlement_trading_day;
mod ctp_statements;
pub(crate) mod database_probe;
pub mod error;
pub(crate) mod evidence_ops;
pub(crate) mod execution_ops;
pub use execution_ops::stage_execution;
pub use json_codec::number_value;
#[cfg(feature = "runtime")]
mod changes;
#[cfg(feature = "runtime")]
pub use changes::{listen_database, unlisten_database};
pub use connection_state::{connection_end, connection_recover};
pub use control_monitor::control_monitor_recover;
#[cfg(feature = "python")]
pub use control_monitor::{QuotaFrames, QuotaMonitor, QuotaSample};
pub use receipts::{lock_account, recover_interrupted};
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
pub mod log_reader;
#[cfg(feature = "python")]
mod logging_python;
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
    pub use crate::accounts::{
        account_get, account_runtime_valid, account_update, last_execution,
        latest_cash_flow_change, latest_execution_event, validate_weight_precision,
    };
    pub use crate::analysis::settlement::save as settlement_fees;
    pub use crate::analysis::{
        account_returns, manual_quotes::save as save_corrections, query as analysis_query,
    };
    pub use crate::changes::{listen_database, unlisten_database};
    pub use crate::control_policy::{
        ensure_compatible, parse_override, resolve, EffectiveAccountControlPolicy,
    };
    pub use crate::ctp_statements::operation as statements;
    pub use crate::portfolio_ops::portfolio_query;

    pub use crate::asset_ops::{asset_snapshot_latest, asset_snapshot_write};
    pub use crate::business_facts_ops::freeze_execution_input;
    pub use crate::cash_flows::operation as cash_flows;
    pub use crate::connection_state::{config_key, connection_begin, connection_observe};
    pub use crate::control_monitor::control_monitor_recover;
    pub use crate::execution_ops::persist_execution_state;
    pub use crate::execution_reads::{account_order_links, execution_read, order_execution_links};
    pub use crate::portfolio_ops::portfolio_operation;
    pub use crate::receipts::{accept, cancel, lookup, open, start};
    pub use crate::schedule::record_schedule_skip;
    pub use crate::supplements::{cancel_groups, create_group, fingerprint, recover_supplements};
    pub use crate::target_ops::{
        account_target_view, append_account_target, latest_account_target, target_operation,
    };
    pub use crate::target_view::{sizing_config, sizing_weights};
}
#[cfg(feature = "python")]
pub mod history;
#[cfg(feature = "python")]
pub mod server {
    pub use crate::evidence_ops::{
        collect_evidence_with_control, evidence_local_time, evidence_naive_time,
    };
    pub use crate::migrations::migration_upgrade;
    pub use crate::notification_context::build as execution_notification_context;

    pub fn evidence_reconciliation(
        result: &serde_json::Value,
        before: &serde_json::Value,
        input: &serde_json::Value,
    ) -> serde_json::Value {
        crate::execution_view::from_facts(result, before, input)["reconciliation"].take()
    }

    pub fn evidence_json(value: &serde_json::Value) -> Result<String, String> {
        crate::json_codec::dumps(value)
    }

    pub use crate::accounts::{
        account_archive, account_copy, account_create, account_create_replay, account_delete,
        account_next_run_context, copy_settings, public_account,
    };
    pub use crate::algorithm_discovery::scan_directory as scan_algorithm_directory;
    pub use crate::analysis::{
        income::operation as income_statement, update as analysis_update, LOGIC_VERSION,
    };
    pub use crate::analysis_ops::commit_confirmed;
    pub use crate::browser_feed::batch as browser_notification_batch;
    pub use crate::control_monitor::save_call_limits;
    pub use crate::control_policy::{ensure_compatible, ConfigError};
    pub use crate::database_probe::probe as database_probe;
    pub use crate::notifications::{
        claim as notification_claim, context_data as notification_context_data,
        finish as notification_finish, get_system as system_notification,
        preview as notification_preview, record_system as notification_record_system,
        recover as notification_recover, scripts as notification_scripts,
        system_event as notification_is_system,
    };
    pub use crate::receipts::{lock_supervisor, recover_on_startup};
    pub use crate::time_check::{
        claim as time_check_claim, persist as time_check_persist, save as time_check_save,
        start as time_check_start,
    };
    pub use crate::transfer_ops::server as transfer;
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
