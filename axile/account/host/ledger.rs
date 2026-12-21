//! SDK 的 Ledger 对象和账户访问同一份 Rust Resident。读写期间不调用插件。
use crate::{
    accounting::{self, payload, PyLedger, PyOrder, TradeWriter},
    runtime::Result,
};
use axile_accounting::{activity::TradeRow, assets::DEGRADED_SOURCES, resident::Resident};
use pyo3::prelude::*;
use serde_json::{json, Value};
use std::sync::Arc;

#[derive(Clone)]
pub(crate) struct Ledger(pub Arc<Py<PyLedger>>);

impl Ledger {
    pub fn read<T>(&self, f: impl FnOnce(&Resident) -> T) -> T {
        Python::attach(|py| f(&self.0.borrow(py).0))
    }
    pub fn write<T>(&self, f: impl FnOnce(&mut Resident) -> T) -> T {
        Python::attach(|py| f(&mut self.0.borrow_mut(py).0))
    }
    pub fn start_writer(&self, path: &str, account: i64) -> Result<TradeWriter> {
        Ok(Python::attach(|py| {
            TradeWriter::start(py, &self.0, path, account)
        })?)
    }
    pub fn close_writer(&self, writer: TradeWriter) -> Result<()> {
        Ok(writer.close(&self.0)?)
    }
    pub fn uncertain(&self, reason: &str) -> Result<()> {
        Python::attach(|py| self.0.borrow_mut(py).invalidate_orders(py, reason.into()));
        Ok(())
    }
    pub fn disconnect(&self, now: String) -> Result<()> {
        Python::attach(|py| self.0.borrow_mut(py).disconnect(py, None, Some(now)));
        Ok(())
    }
    pub fn trading_day(&self, day: String) -> Result<bool> {
        Ok(Python::attach(|py| self.0.borrow_mut(py).trading_day(day))?)
    }
    pub fn trades(&self, rows: Vec<TradeRow>, errors: &mut Vec<String>) -> Result<()> {
        Python::attach(|py| {
            let mut ledger = self.0.borrow_mut(py);
            for row in rows {
                if let Err(error) = ledger.0.historical_trade(row) {
                    errors.push(crate::runtime::Error::from(error).message);
                }
            }
            Ok(ledger.publish_trades()?)
        })
    }
    pub fn error(&self) -> Result<bool> {
        Ok(self.read(|book| book.error().is_some()))
    }
    pub fn outstanding(&self) -> Result<bool> {
        Ok(self.read(|book| book.session.has_outstanding()))
    }
    pub fn interruption(&self) -> Result<Option<String>> {
        Ok(self.read(|book| book.interruption().map(String::from)))
    }
    pub fn prepare_execution(&self, key: &str) -> Result<()> {
        Ok(self.write(|book| book.prepare_execution(key))?)
    }
    pub fn initial_execution(&self, key: &str, positions: bool) -> Result<()> {
        Ok(self.read(|book| book.initial_execution(Some(key), positions).map(|_| ()))?)
    }
    pub fn end_execution(&self) -> Result<()> {
        self.write(Resident::end_execution);
        Ok(())
    }
    pub fn closed_reason(&self) -> Result<(&'static str, Option<&'static str>)> {
        Ok(self.read(|book| book.closed_reason(false)))
    }
    pub fn closed_result(&self) -> Result<Value> {
        let closed = self.read(Resident::closed_session);
        Python::attach(|py| {
            Ok(payload(
                accounting::closed_result(py, closed)?.bind(py).as_any(),
            )?)
        })
    }
    pub fn clear_targets(&self, include_frozen: bool) -> Result<(Value, Value)> {
        let (current, previous) = self.read(|book| book.clear_targets(include_frozen))?;
        Ok((json!(current), json!(previous)))
    }
    pub fn assets(&self) -> Result<Value> {
        Python::attach(|py| {
            let assets = self.0.borrow(py).read_assets(py, None, None)?;
            Ok(payload(Bound::new(py, assets)?.as_any())?)
        })
    }
    pub fn execution_orders(&self, key: &str) -> Result<Option<Value>> {
        let orders = self.read(|book| {
            if book.execution() == Some(key) {
                book.result_orders(None).0
            } else {
                Vec::new()
            }
        });
        if orders.is_empty() {
            return Ok(None);
        }
        Python::attach(|py| {
            let mut symbols = json!({});
            for row in orders {
                let symbol = row.0 .0.clone();
                if symbols[&symbol].is_null() {
                    symbols[&symbol] = json!({"symbol":symbol,"orders":[]});
                }
                symbols[&symbol]["orders"]
                    .as_array_mut()
                    .unwrap()
                    .push(payload(Bound::new(py, PyOrder::from(row))?.as_any())?);
            }
            Ok(Some(symbols))
        })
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
