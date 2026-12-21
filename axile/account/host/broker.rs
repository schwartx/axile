use super::{
    catalog::{instruments, Instruments},
    risk::Lease,
    Account, Ledger, Services,
};
use crate::{
    accounting::{payload, PyOrder, PyTrade},
    runtime::{pb, Error, Result},
};
use axile_accounting::{
    activity::{OrderRow, TradeRow},
    resident::Key,
    sizing::Specification,
};
use axile_storage::python::json_to_py;
use pyo3::{prelude::*, types::PyDict};
use serde_json::Value;
use std::{
    collections::HashMap,
    sync::{Arc, OnceLock},
};

pub(crate) struct Broker {
    pub(super) plugin: Py<PyAny>,
    pub(super) catalog: OnceLock<Py<Instruments>>,
    ledger: Ledger,
}

pub(crate) struct Progress(Py<PyAny>);
impl Progress {
    pub fn finish(&self, issue: Option<&Error>) -> Result<()> {
        Python::attach(|py| {
            let args = issue.map(|e| json_to_py(py, &e.details)).transpose()?;
            self.0.call1(py, (args,))?;
            Ok(())
        })
    }
}

type Prices = (
    Vec<(String, f64, Specification, Value)>,
    HashMap<String, Value>,
);

impl Broker {
    pub fn new(py: Python<'_>, plugin: Py<PyAny>) -> PyResult<Self> {
        let ledger = Ledger(Arc::new(plugin.getattr(py, "ledger")?.extract(py)?));
        Ok(Self {
            plugin,
            catalog: OnceLock::new(),
            ledger,
        })
    }

    pub fn ledger(&self) -> Ledger {
        self.ledger.clone()
    }
    pub fn bind(&self, account: &Arc<Account>) -> Result<()> {
        Python::attach(|py| {
            let sdk = self.plugin.bind(py);
            let services = Bound::new(py, Services(Arc::downgrade(account)))?;
            let catalog = Bound::new(
                py,
                Instruments {
                    owner: Arc::downgrade(account),
                    source: Default::default(),
                    instrument: sdk.getattr("instrument_type")?.unbind(),
                    error: sdk.getattr("catalog_error")?.unbind(),
                },
            )?;
            sdk.setattr("services", &services)?;
            sdk.setattr("risk", &services)?;
            sdk.setattr("replay_recorder", &services)?;
            sdk.setattr("catalog", &catalog)?;
            let _ = self.catalog.set(catalog.unbind());
            Ok(())
        })
    }

    pub(super) fn call<T>(&self, f: impl FnOnce(&Bound<'_, PyAny>) -> PyResult<T>) -> Result<T> {
        Ok(Python::attach(|py| f(self.plugin.bind(py)))?)
    }

    pub fn login(&self) -> Result<()> {
        self.call(|sdk| sdk.call_method0("login").map(drop))
    }
    pub fn create(&self) -> Result<()> {
        self.call(|sdk| sdk.call_method0("create").map(drop))
    }
    pub fn connect(&self) -> Result<()> {
        self.call(|sdk| sdk.call_method0("connect").map(drop))
    }
    pub fn connected(&self) -> Result<bool> {
        self.call(|sdk| {
            sdk.getattr("broker")?
                .call_method0("is_connected")?
                .extract()
        })
    }
    pub fn close(&self) -> Result<()> {
        self.call(|sdk| sdk.call_method0("close").map(drop))
    }
    pub fn revision(&self) -> Result<Option<(u64, bool)>> {
        self.call(|sdk| {
            let broker = sdk.getattr("broker")?;
            if broker.is_none() {
                return Ok(None);
            }
            Ok(Some((
                broker.call_method0("connection_revision")?.extract()?,
                broker
                    .call_method0("connection_recovery_in_progress")?
                    .extract()?,
            )))
        })
    }
    pub fn progress(&self, connected: bool) -> Result<Progress> {
        self.call(|sdk| {
            Ok(Progress(
                sdk.call_method1("progress", (connected,))?.unbind(),
            ))
        })
    }
    pub fn step(&self, name: &str, status: &str, details: &Value) -> Result<()> {
        self.call(|sdk| {
            sdk.getattr("broker")?
                .getattr("connection")?
                .call_method1("step", (name, status, json_to_py(sdk.py(), details)?))?;
            Ok(())
        })
    }
    pub fn market_status(&self) -> Result<Option<String>> {
        self.call(|sdk| sdk.call_method0("market_status")?.extract())
    }
    pub fn estimate(&self, subscribed: bool) -> Result<Value> {
        self.call(|sdk| payload(&sdk.call_method1("estimate", (subscribed,))?))
    }
    pub fn canonical(&self, symbol: &str) -> Result<String> {
        self.call(|sdk| sdk.call_method1("canonical", (symbol,))?.extract())
    }
    pub fn assets(&self) -> Result<Value> {
        self.call(|sdk| payload(&sdk.call_method0("assets")?))
    }
    pub fn cash_flows(&self) -> Result<Value> {
        self.call(|sdk| payload(&sdk.call_method0("cash_flows")?))
    }
    pub fn income(&self, day: &str) -> Result<Vec<pb::Income>> {
        self.call(|sdk| {
            sdk.call_method1("income", (day,))?
                .try_iter()?
                .map(|item| {
                    let row = item?;
                    let get = |key: &str| row.getattr(key);
                    Ok(pb::Income {
                        external_id: get("external_id")?.extract()?,
                        kind: get("kind")?.extract()?,
                        category: get("category")?.extract()?,
                        amount: get("amount")?.extract()?,
                        currency: get("currency")?.extract()?,
                        occurred_at: get("occurred_at")?.call_method0("isoformat")?.extract()?,
                        symbol: get("symbol")?.extract()?,
                        trade_id: get("trade_id")?.extract()?,
                    })
                })
                .collect()
        })
    }
    pub fn signal_parameters(&self, symbols: Vec<String>) -> Result<Value> {
        self.call(|sdk| payload(&sdk.call_method1("signal_parameters", (symbols,))?))
    }
    pub fn margin_rates(&self, symbol: &str) -> Result<Value> {
        self.call(|sdk| payload(&sdk.call_method1("margin_rates", (symbol,))?))
    }
    pub fn signal_rates(&self, symbol: &str) -> Result<Value> {
        self.call(|sdk| payload(&sdk.call_method1("signal_rates", (symbol,))?))
    }
    pub fn commission_rates(&self, symbol: &str) -> Result<Value> {
        self.call(|sdk| payload(&sdk.call_method1("commission_rates", (symbol,))?))
    }
    pub fn statement(&self, day: &str) -> Result<Value> {
        self.call(|sdk| payload(&sdk.call_method1("statement", (day,))?))
    }
    pub fn valuation_quote(&self, symbol: &str) -> Result<Value> {
        self.call(|sdk| payload(&sdk.call_method1("valuation_quote", (symbol,))?))
    }
    pub fn product_instruments(&self, symbols: Vec<String>) -> Result<Vec<pb::Instrument>> {
        self.call(|sdk| instruments(&sdk.call_method1("product_instruments", (symbols,))?))
    }
    pub fn validate_cancel(&self, key: &Key) -> Result<()> {
        self.call(|sdk| {
            sdk.call_method1("validate_cancel", (&key.0, &key.1)).map(drop)
        })
    }
    pub fn cancel(&self, key: &Key, event: &str) -> Result<bool> {
        self.call(|sdk| {
            sdk.call_method1("cancel", (&key.0, &key.1, event))?
                .extract()
        })
    }
    pub fn refresh_orders(&self) -> Result<()> {
        self.call(|sdk| {
            sdk.call_method0("refresh_orders")?;
            Ok(())
        })
    }
    pub fn reconcile_order(&self, key: &Key) -> Result<()> {
        self.call(|sdk| {
            sdk.call_method1("reconcile_order", (&key.0, &key.1))?;
            Ok(())
        })
    }
    pub fn recent_orders(&self, symbol: Option<&str>) -> Result<Vec<OrderRow>> {
        self.call(|sdk| {
            sdk.call_method1("recent_orders", (symbol,))?
                .try_iter()?
                .map(|row| Ok(row?.cast::<PyOrder>()?.get().row.clone()))
                .collect()
        })
    }
    pub fn recent_trades(&self, symbol: Option<&str>) -> Result<Vec<TradeRow>> {
        self.call(|sdk| {
            sdk.call_method1("recent_trades", (symbol,))?
                .try_iter()?
                .map(|row| Ok(row?.cast::<PyTrade>()?.get().row.clone()))
                .collect()
        })
    }
    pub fn repair_trades(&self) -> Result<Vec<Value>> {
        self.call(|sdk| {
            sdk.call_method0("repair_trades")?
                .try_iter()?
                .map(|row| payload(&row?))
                .collect()
        })
    }
    pub fn history_prices(&self, symbol: &str, closes: Vec<i64>) -> Result<HashMap<i64, f64>> {
        self.call(|sdk| {
            sdk.call_method1("history_prices", (symbol, closes))?
                .extract()
        })
    }
    pub fn history_trades(&self, orders: &[Value]) -> Result<Vec<Value>> {
        self.call(|sdk| {
            sdk.call_method1(
                "history_trades",
                (json_to_py(sdk.py(), &Value::Array(orders.to_vec()))?,),
            )?
            .try_iter()?
            .map(|row| payload(&row?))
            .collect()
        })
    }
    pub fn split_positions(&self) -> Result<bool> {
        self.call(|sdk| sdk.call_method0("split_positions")?.extract())
    }
    pub fn account_mark(&self) -> Result<Value> {
        self.call(|sdk| payload(&sdk.getattr("broker")?.getattr("account_mark")?))
    }
    pub fn resolve_symbols(&self, facts: &mut Value, key: Option<&str>) -> Result<()> {
        let resolved = self.call(|sdk| {
            payload(&sdk.call_method1("resolve_symbols", (json_to_py(sdk.py(), facts)?, key))?)
        })?;
        if let Value::Object(data) = resolved {
            facts.as_object_mut().unwrap().extend(data);
        }
        Ok(())
    }
    pub fn sizing_inputs(&self, prices: &Value, facts: &Value) -> Result<Prices> {
        self.call(|sdk| {
            let py = sdk.py();
            let rows = sdk.call_method1(
                "sizing_inputs",
                (json_to_py(py, prices)?, json_to_py(py, facts)?),
            )?;
            let mut inputs = Vec::new();
            let mut rejected = HashMap::new();
            for (key, row) in rows.cast::<PyDict>()?.iter() {
                let symbol = key.extract()?;
                if row.is_instance_of::<PyDict>() {
                    rejected.insert(symbol, payload(&row)?);
                } else {
                    inputs.push((
                        symbol,
                        row.get_item(0)?.extract()?,
                        row.get_item(1)?.extract()?,
                        payload(&row.get_item(2)?)?,
                    ));
                }
            }
            Ok((inputs, rejected))
        })
    }
}

#[pymethods]
impl Services {
    #[getter]
    fn config_time(&self) -> PyResult<String> {
        Ok(self.account()?.config.lock().unwrap()["updated_at"]
            .as_str()
            .unwrap_or_default()
            .into())
    }
    #[getter]
    fn config(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let config = self.account()?.config.lock().unwrap().clone();
        json_to_py(py, &config)
    }
    #[getter]
    fn ready(&self) -> PyResult<bool> {
        Ok(self.account()?.ready()?)
    }
    #[getter]
    fn primary(&self, py: Python<'_>) -> PyResult<Option<Py<PyAny>>> {
        Ok(self.account()?.risk.primary(py))
    }
    #[getter]
    fn native(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        Ok(self.account()?.risk.native.clone_ref(py).into_any())
    }
    fn background(&self, py: Python<'_>, _config: &Bound<'_, PyAny>) -> PyResult<Lease> {
        let account = self.account()?;
        Ok(py.detach(|| account.risk.lease(&account, None))?)
    }
    fn catalog(
        &self,
        py: Python<'_>,
        _config: &Bound<'_, PyAny>,
        check: Py<PyAny>,
    ) -> PyResult<Lease> {
        let account = self.account()?;
        Ok(py.detach(move || account.risk.lease(&account, Some(check)))?)
    }
    fn progress(&self, key: &str, phase: &str) -> PyResult<()> {
        self.account()?.progress(key, phase);
        Ok(())
    }
    fn advance(&self, count: u32) -> PyResult<()> {
        self.account()?.advance_repair(count);
        Ok(())
    }
    fn observe(&self, observation: &Bound<'_, PyAny>) -> PyResult<()> {
        let account = self.account()?;
        let value = payload(observation)?;
        observation.py().detach(|| account.observe(value));
        Ok(())
    }
    fn changed(&self, source: &str) -> PyResult<()> {
        use pb::watch_request::Topic::*;
        let account = self.account()?;
        let topics: &[_] = match source {
            "QUOTE" => &[Estimate],
            "BALANCE" => &[Assets, Estimate],
            "ORDER" => &[Orders, Activity, Assets, Estimate],
            "FAILURE" => &[Activity, Orders],
            "SESSION" => {
                account.session_changed();
                return Ok(());
            }
            "MARKET" => &[Connection, Estimate],
            _ => return Ok(()),
        };
        for topic in topics {
            account.notify(*topic);
        }
        Ok(())
    }
    fn interrupt(&self, reason: String) -> PyResult<()> {
        let account = self.account()?;
        account.disconnect_execution(reason);
        Ok(account.risk.interrupt()?)
    }
    #[getter]
    fn observer(&self, py: Python<'_>) -> PyResult<Option<Py<PyAny>>> {
        self.account()?.replay.observer(py)
    }
}
