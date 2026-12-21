//! 每个账户持有一份常驻账本。Rust 与 Python 共享同一份持仓、委托和成交记录。
#[macro_use]
pub(crate) mod snapshot;
#[cfg(feature = "python")]
mod api;
#[cfg(feature = "python")]
pub(crate) use api::{command_error, error, views, CommandError, PyTurnover};
#[cfg(feature = "python")]
pub(crate) mod assets;
#[cfg(feature = "python")]
pub(crate) mod facts;
pub(crate) mod quota;
pub(crate) mod risk;
use super::{Error, Result};
use axile_accounting::resident::Key;
use axile_accounting::{activity::TradeRow, assets::DEGRADED_SOURCES, resident::Resident};
pub(crate) use risk::Risk;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex, MutexGuard};

#[derive(Clone)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(
        subclass,
        skip_from_py_object,
        name = "AccountLedger",
        module = "axile.shared._native._trading"
    )
)]
pub(crate) struct Ledger {
    inner: Arc<State>,
}

struct State {
    resident: Mutex<Resident>,
    sender: Mutex<Option<Arc<axile_storage::TradeSender>>>,
    #[cfg(feature = "python")]
    replay: Mutex<Option<Arc<crate::host::replay::Binding>>>,
    cancelling: Mutex<std::collections::HashSet<Key>>,
}

pub(crate) struct TradeWriter(
    std::thread::JoinHandle<std::result::Result<(), axile_storage::error::AnalysisError>>,
);

impl Ledger {
    pub fn new(started: Option<String>) -> Self {
        Self {
            inner: Arc::new(State {
                resident: Mutex::new(Resident::new(started)),
                sender: Default::default(),
                #[cfg(feature = "python")]
                replay: Default::default(),
                cancelling: Default::default(),
            }),
        }
    }
    pub fn lock(&self) -> MutexGuard<'_, Resident> {
        self.inner.resident.lock().unwrap()
    }
    pub fn read<T>(&self, f: impl FnOnce(&Resident) -> T) -> T {
        f(&self.lock())
    }
    pub fn write<T>(&self, f: impl FnOnce(&mut Resident) -> T) -> T {
        f(&mut self.lock())
    }
    pub fn start_writer(&self, path: &str, id: i64) -> Result<TradeWriter> {
        let (send, worker) = axile_storage::start_trade_writer(path.into(), id)?;
        *self.inner.sender.lock().unwrap() = Some(send);
        Ok(TradeWriter(worker))
    }
    pub fn close_writer(&self, writer: TradeWriter) -> Result<()> {
        let result = self.publish_trades();
        self.inner.sender.lock().unwrap().take();
        writer
            .0
            .join()
            .map_err(|_| Error::internal("账户成交写入线程异常退出"))??;
        result
    }
    pub fn publish_trades(&self) -> Result<()> {
        if let Some(send) = self.inner.sender.lock().unwrap().as_ref() {
            let rows = self.write(Resident::take_account_trades);
            if !rows.is_empty() {
                send.send((rows, None))
                    .map_err(|_| Error::internal("账户成交接收端已退出"))?;
            }
        }
        Ok(())
    }
    pub fn trading_day(&self, day: String) -> Result<bool> {
        self.publish_trades()?;
        Ok(self.lock().trading_day(day))
    }
    pub fn trades(&self, rows: Vec<TradeRow>, errors: &mut Vec<String>) -> Result<()> {
        self.write(|ledger| {
            for row in rows {
                if let Err(error) = ledger.historical_trade(row) {
                    errors.push(Error::from(error).message);
                }
            }
        });
        self.publish_trades()
    }
    pub(crate) fn record_metadata(
        &self,
        key: Key,
        metadata: axile_accounting::session::OrderMetadata,
    ) -> Result<Option<axile_accounting::activity::OrderRow>> {
        self.lock().remember_metadata(key.clone(), metadata);
        self.publish_trades()?;
        Ok(self.lock().terminal_order(key))
    }

    pub(crate) fn begin_cancel(&self, key: Key) -> bool {
        self.inner.cancelling.lock().unwrap().insert(key)
    }

    pub(crate) fn end_cancel(&self, key: &Key) {
        self.inner.cancelling.lock().unwrap().remove(key);
    }

    pub fn execution_orders(&self, id: &str) -> Vec<axile_accounting::activity::OrderRow> {
        let book = self.lock();
        if book.execution() == Some(id) {
            book.result_orders(None).0
        } else {
            Vec::new()
        }
    }
    pub(crate) fn expire_orders(&self) {
        let mut book = self.lock();
        book.expire_orders();
        #[cfg(feature = "python")]
        self.capture_invalidated(book);
    }

    pub fn invalidate_orders(&self, reason: &str) {
        let mut book = self.lock();
        #[cfg(feature = "python")]
        let version = book.order_version();
        book.invalidate_orders(reason.into());
        #[cfg(feature = "python")]
        if version != book.order_version() {
            self.capture_invalidated(book);
        }
    }
    pub fn clear_targets(&self, include_frozen: bool) -> Result<(Value, Value)> {
        let (current, previous) = self.read(|book| book.clear_targets(include_frozen))?;
        Ok((json!(current), json!(previous)))
    }
    pub fn notification_assets(&self, current: &Value, snapshot: &Value) -> Result<Value> {
        let degraded = |assets: &Value| {
            assets["source"]
                .as_str()
                .is_some_and(|source| DEGRADED_SOURCES.contains(&source))
        };
        if degraded(current) && !snapshot["assets"].is_null() && !degraded(&snapshot["assets"]) {
            return Ok(snapshot["assets"].clone());
        }
        let mut assets = current.clone();
        if !degraded(current)
            && current["market_value"].is_null()
            && snapshot["unit_values"].is_object()
        {
            if let Some(positions) = assets.get_mut("positions").and_then(Value::as_array_mut) {
                for pos in positions.iter_mut().filter(|p| p["market_value"].is_null()) {
                    let price =
                        &snapshot["unit_values"][pos["symbol"].as_str().unwrap_or_default()];
                    if let (Some(unit), Some(size)) = (price.as_f64(), pos["volume"].as_f64()) {
                        pos["market_value"] = json!(size * unit);
                    }
                }
                let total: Option<f64> = positions.iter().map(|p| p["market_value"].as_f64()).sum();
                assets["market_value"] = json!(total);
            }
        }
        Ok(assets)
    }
}
