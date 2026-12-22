//! Embed the same account worker in a Tokio application, without libpython.
use super::{clock::Clock, Account, Ledger, Result, Running, Startup};
use axile_accounting::engine::{PositionView, QuoteRequest};
use serde_json::{json, Value};
use std::{collections::BTreeMap, sync::Arc};

/// The host supplies its portfolio and one order decision per execution leg.
/// Both callbacks run on account workers. Neither gets the broker handle.
pub struct Strategy {
    /// Account id, calculation settings -> signed target weights.
    pub targets: fn(i64, &Value) -> Result<BTreeMap<String, f64>>,
    /// Symbol, selected algorithm, book and position -> (quantity, price, market, retain).
    /// None requests the remaining quantity, subject to the engine's limits.
    pub order: fn(&str, &Value, &Value, PositionView) -> Result<QuoteRequest>,
}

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
    if token.is_empty() {
        return Err(super::Error::invalid("账户访问令牌不能为空"));
    }
    let ledger = Ledger::new(Some(clock.now()));
    Account::start(
        Startup {
            database,
            account_id,
            token,
            socket: None,
            diagnostic: false,
            settings: json!({}),
            clock,
            strategy,
        },
        ledger,
    )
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

impl Account {
    pub(super) fn portfolio(&self, _: &str, key: Option<&str>, settings: &Value) -> Result<Value> {
        let mut settings = settings.clone();
        let assets = match key {
            Some(key) => Some(self.broker()?.initial_assets(key, false)?),
            None if settings["ready"] == true => Some(self.broker()?.assets(None, false)?),
            None => None,
        };
        settings["assets"] = assets
            .as_ref()
            .map(super::ledger::snapshot::basis_json)
            .unwrap_or_default();
        let targets = (self.strategy.targets)(self.account_id, &settings)?;
        if targets.values().any(|v| !v.is_finite()) {
            return Err(super::Error::invalid("目标权重必须是有限数"));
        }
        Ok(json!({"mode":"weight","targets":targets,"reference_quotes":{}}))
    }
}
