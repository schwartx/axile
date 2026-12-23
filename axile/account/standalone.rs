//! Embed the same account worker in a Tokio application, without libpython.
use super::Strategy;
use super::{clock::Clock, Account, Result, Running, Startup};
use serde_json::Value;
use std::sync::Arc;

/// Run the read-only connection checks on a blocking thread in the Tokio runtime.
pub fn validate_connection(
    id: &str,
    config: Value,
    progress: std::sync::mpsc::Sender<Value>,
) -> Result<Value> {
    super::Broker::validate(id, config, progress)
}

/// Start one configured account in the current Tokio runtime.
/// The returned port serves the authenticated account protocol.
pub fn start_account(
    database: String,
    account_id: i64,
    token: String,
    clock: Arc<Clock>,
    strategy: Strategy,
) -> Result<Option<Running>> {
    Account::start(Startup {
        database,
        account_id,
        token,
        socket: None,
        diagnostic: false,
        notification_hash: String::new(),
        notify_timeout: false,
        clock,
        strategy,
    })
}

impl Running {
    pub fn instance_id(&self) -> &str {
        &self.account.instance
    }
    pub fn config_key(&self) -> &str {
        &self.account.key
    }
    pub fn stop(&self) {
        self.account.stop(false);
    }
}
