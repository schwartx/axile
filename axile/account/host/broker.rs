use super::{
    catalog::{instruments, Instruments},
    risk::Lease,
    Account, Ledger, Services,
};
use crate::{
    host::{self,payload, PyOrder, PyTrade},
    runtime::{pb, Error, Result},
};
use axile_accounting::{
    activity::{OrderRow, TradeRow},
    resident::Key,
    sizing::Specification,
};
use axile_storage::python::json_to_py;
use pyo3::{prelude::*, types::PyDict};
use serde_json::{json,Value};
use axile_accounting::resident::Resident;
use std::{
    collections::HashMap,
    sync::{Arc, OnceLock},
};

pub(crate) struct Broker {
    pub(super) plugin: Py<PyAny>,
    pub(super) catalog: OnceLock<Py<Instruments>>,
    ledger: Ledger,
    view: Py<crate::host::PyLedger>,
    replay: Arc<super::Replay>,
}

pub(crate) struct Progress(Py<PyAny>);
impl ProgressSink for Progress {
    fn finish(&self, issue: Option<&Error>) -> Result<()> {
        Python::attach(|py| {
            let args = issue.map(|e| json_to_py(py, &e.details)).transpose()?;
            self.0.call1(py, (args,))?;
            Ok(())
        })
    }
}

use crate::runtime::plugin::{BrokerHost, Prices, ProgressSink, Recording};
impl Broker {
    pub fn new(py: Python<'_>, plugin: Py<PyAny>) -> PyResult<Self> {
        let ledger = plugin.bind(py).getattr("ledger")?.cast::<crate::host::PyLedger>()?.try_borrow()?.0.clone();
        let view:Py<crate::host::PyLedger>=plugin.getattr(py,"ledger")?.extract(py)?;
        Ok(Self {
            plugin,
            catalog: OnceLock::new(),
            ledger,
            replay: super::Replay::new(view.clone_ref(py)),view,
        })
    }

    pub(super) fn call<T>(&self, f: impl FnOnce(&Bound<'_, PyAny>) -> PyResult<T>) -> Result<T> {
        Ok(Python::attach(|py| f(self.plugin.bind(py)))?)
    }

}
impl BrokerHost for Broker {
    fn closed_result(&self) -> Result<Value> {
        let closed = self.ledger.read(Resident::closed_session);
        Python::attach(|py| {
            Ok(payload(
                host::closed_result(py, closed)?.bind(py).as_any(),
            )?)
        })
    }
    fn ledger_assets(&self) -> Result<Value> {
        Python::attach(|py| {
            let assets = self.view.borrow(py).read_assets(py, None, None)?;
            Ok(payload(Bound::new(py, assets)?.as_any())?)
        })
    }
    fn execution_orders(&self, key: &str) -> Result<Option<Value>> {
        let orders = self.ledger.read(|book| {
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
    fn invalidate_orders(&self,reason:&str)->Result<()>{
        Python::attach(|py|self.view.borrow_mut(py).invalidate_orders(py,reason.into())); Ok(())
    }
    fn disconnect_ledger(&self,now:String)->Result<()>{
        Python::attach(|py|self.view.borrow_mut(py).disconnect(py,None,Some(now))); Ok(())
    }
    fn recording(&self)->Arc<dyn Recording>{self.replay.clone()}
    fn ledger(&self) -> Ledger {
        self.ledger.clone()
    }
    fn bind(&self, account: &Arc<Account>) -> Result<()> {
        Python::attach(|py| {
            let sdk = self.plugin.bind(py);
            let services = Bound::new(py, Services(Arc::downgrade(account),self.replay.clone()))?;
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

    fn fetch(&self, request: pb::InstrumentsRequest) -> Result<pb::Instruments> {
        Python::attach(|py| {
            let catalog = self.catalog.get().unwrap().get();
            let expired = || Error::unavailable("合约来源已经失效");
            let query = catalog
                .source
                .lock()
                .unwrap()
                .as_ref()
                .filter(|(epoch, _)| epoch == &request.source_epoch)
                .map(|(_, query)| query.clone_ref(py))
                .ok_or_else(expired)?;
            let rows = query.call1(py, ((!request.full).then_some(request.symbols),))?;
            if catalog
                .source
                .lock()
                .unwrap()
                .as_ref()
                .is_none_or(|(epoch, _)| epoch != &request.source_epoch)
            {
                return Err(expired());
            }
            Ok(pb::Instruments {
                rows: instruments(rows.bind(py))?,
            })
        })
    }
    fn login(&self) -> Result<()> {
        self.call(|sdk| sdk.call_method0("login").map(drop))
    }
    fn create(&self) -> Result<()> {
        self.call(|sdk| sdk.call_method0("create").map(drop))
    }
    fn connect(&self) -> Result<()> {
        self.call(|sdk| sdk.call_method0("connect").map(drop))
    }
    fn connected(&self) -> Result<bool> {
        self.call(|sdk| {
            sdk.getattr("broker")?
                .call_method0("is_connected")?
                .extract()
        })
    }
    fn close(&self) -> Result<()> {
        self.call(|sdk| sdk.call_method0("close").map(drop))
    }
    fn revision(&self) -> Result<Option<(u64, bool)>> {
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
    fn progress(&self, connected: bool) -> Result<Box<dyn ProgressSink>> {
        self.call(|sdk| {
            Ok(Box::new(Progress(
                sdk.call_method1("progress", (connected,))?.unbind(),
            )) as Box<dyn ProgressSink>)
        })
    }
    fn step(&self, name: &str, status: &str, details: &Value) -> Result<()> {
        self.call(|sdk| {
            sdk.getattr("broker")?
                .getattr("connection")?
                .call_method1("step", (name, status, json_to_py(sdk.py(), details)?))?;
            Ok(())
        })
    }
    fn market_status(&self) -> Result<Option<String>> {
        self.call(|sdk| sdk.call_method0("market_status")?.extract())
    }
    fn estimate(&self, subscribed: bool) -> Result<Value> {
        self.call(|sdk| payload(&sdk.call_method1("estimate", (subscribed,))?))
    }
    fn canonical(&self, symbol: &str) -> Result<String> {
        self.call(|sdk| sdk.call_method1("canonical", (symbol,))?.extract())
    }
    fn assets(&self) -> Result<Value> {
        self.call(|sdk| payload(&sdk.call_method0("assets")?))
    }
    fn cash_flows(&self) -> Result<Value> {
        self.call(|sdk| payload(&sdk.call_method0("cash_flows")?))
    }
    fn income(&self, day: &str) -> Result<Vec<pb::Income>> {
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
    fn signal_parameters(&self, symbols: Vec<String>) -> Result<Value> {
        self.call(|sdk| payload(&sdk.call_method1("signal_parameters", (symbols,))?))
    }
    fn margin_rates(&self, symbol: &str) -> Result<Value> {
        self.call(|sdk| payload(&sdk.call_method1("margin_rates", (symbol,))?))
    }
    fn signal_rates(&self, symbol: &str) -> Result<Value> {
        self.call(|sdk| payload(&sdk.call_method1("signal_rates", (symbol,))?))
    }
    fn commission_rates(&self, symbol: &str) -> Result<Value> {
        self.call(|sdk| payload(&sdk.call_method1("commission_rates", (symbol,))?))
    }
    fn statement(&self, day: &str) -> Result<Value> {
        self.call(|sdk| payload(&sdk.call_method1("statement", (day,))?))
    }
    fn valuation_quote(&self, symbol: &str) -> Result<Value> {
        self.call(|sdk| payload(&sdk.call_method1("valuation_quote", (symbol,))?))
    }
    fn product_instruments(&self, symbols: Vec<String>) -> Result<Vec<pb::Instrument>> {
        self.call(|sdk| instruments(&sdk.call_method1("product_instruments", (symbols,))?))
    }
    fn validate_cancel(&self, key: &Key) -> Result<()> {
        self.call(|sdk| {
            sdk.call_method1("validate_cancel", (&key.0, &key.1))
                .map(drop)
        })
    }
    fn cancel(&self, key: &Key, event: &str) -> Result<bool> {
        self.call(|sdk| crate::host::manual_cancel(sdk, key, event))
    }
    fn refresh_orders(&self) -> Result<()> {
        self.call(|sdk| {
            sdk.call_method0("refresh_orders")?;
            Ok(())
        })
    }
    fn reconcile_order(&self, key: &Key) -> Result<()> {
        self.call(|sdk| {
            sdk.call_method1("reconcile_order", (&key.0, &key.1))?;
            Ok(())
        })
    }
    fn recent_orders(&self, symbol: Option<&str>) -> Result<Vec<OrderRow>> {
        self.call(|sdk| {
            sdk.call_method1("recent_orders", (symbol,))?
                .try_iter()?
                .map(|row| Ok(row?.cast::<PyOrder>()?.get().row.clone()))
                .collect()
        })
    }
    fn recent_trades(&self, symbol: Option<&str>) -> Result<Vec<TradeRow>> {
        self.call(|sdk| {
            sdk.call_method1("recent_trades", (symbol,))?
                .try_iter()?
                .map(|row| Ok(row?.cast::<PyTrade>()?.get().row.clone()))
                .collect()
        })
    }
    fn repair_trades(&self) -> Result<Vec<Value>> {
        self.call(|sdk| {
            sdk.call_method0("repair_trades")?
                .try_iter()?
                .map(|row| payload(&row?))
                .collect()
        })
    }
    fn history_prices(&self, symbol: &str, closes: Vec<i64>) -> Result<HashMap<i64, f64>> {
        self.call(|sdk| {
            sdk.call_method1("history_prices", (symbol, closes))?
                .extract()
        })
    }
    fn history_trades(&self, orders: &[Value]) -> Result<Vec<Value>> {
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
    fn split_positions(&self) -> Result<bool> {
        self.call(|sdk| sdk.call_method0("split_positions")?.extract())
    }
    fn account_mark(&self) -> Result<Value> {
        self.call(|sdk| payload(&sdk.getattr("broker")?.getattr("account_mark")?))
    }
    fn resolve_symbols(&self, facts: &mut Value, key: Option<&str>) -> Result<()> {
        self.call(|sdk| {
            let broker: String = sdk.getattr("broker_type")?.extract()?;
            let futures = matches!(broker.as_str(), "ctp" | "tq");
            let scope = |code: &str| {
                futures && axile_accounting::engine::futures_scope(code).as_deref() == Some(code)
            };
            let mappings = ["curr_target", "last_target", "trade_rules"];
            let lists = [
                "forbidden_symbols",
                "risk_symbols",
                "portfolio_closed_symbols",
            ];
            for field in mappings {
                if facts[field].is_null() {
                    facts[field] = serde_json::json!({});
                }
            }
            for field in lists {
                if facts[field].is_null() {
                    facts[field] = serde_json::json!([]);
                }
            }
            let resolve = if futures {
                let mut symbols = Vec::new();
                for field in mappings {
                    symbols.extend(facts[field].as_object().unwrap().keys().cloned());
                }
                for field in lists {
                    for code in facts[field].as_array().unwrap() {
                        let code = code.as_str().unwrap();
                        if !scope(code) {
                            symbols.push(code.to_owned());
                        }
                    }
                }
                sdk.call_method1("prepare_symbols", (symbols, key))?
            } else if broker == "gm" {
                sdk.getattr("broker")?.getattr("_normalize_symbol")?
            } else {
                return Ok(());
            };
            // 一个柜台代码可以有多个别名，配置相互冲突时不能静默覆盖。
            for field in mappings {
                let mut values = serde_json::Map::new();
                let mut sources = HashMap::new();
                for (raw, value) in facts[field].as_object().unwrap() {
                    let code = resolve.call1((raw,))?.extract::<String>()?;
                    if values.get(&code).is_some_and(|old| old != value) {
                        return Err(pyo3::exceptions::PyValueError::new_err(format!(
                            "{broker} 代码 {} 与 {raw} 都对应 {code}，但配置不一致",
                            sources[&code]
                        )));
                    }
                    sources.entry(code.clone()).or_insert(raw);
                    values.insert(code, value.clone());
                }
                facts[field] = Value::Object(values);
            }
            for field in lists {
                let mut seen = std::collections::HashSet::new();
                let mut values = Vec::new();
                for raw in facts[field].as_array().unwrap() {
                    let raw = raw.as_str().unwrap();
                    let code = if scope(raw) {
                        raw.to_owned()
                    } else {
                        resolve.call1((raw,))?.extract()?
                    };
                    if seen.insert(code.clone()) {
                        values.push(Value::String(code));
                    }
                }
                facts[field] = Value::Array(values);
            }
            Ok(())
        })
    }

    fn sizing_inputs(&self, prices: &[(&str, f64)], facts: &Value) -> Result<Prices> {
        self.call(|sdk| {
            let py = sdk.py();
            let pricing = py.import("axile.shared.pricing")?;
            let serialize = py
                .import("axile.shared.serialization")?
                .getattr("to_payload")?;
            let kw = PyDict::new(py);
            kw.set_item("execution", py.None())?;
            let assets =
                sdk.getattr("ledger")?
                    .call_method("read_assets", (py.None(),), Some(&kw))?;
            let symbols = prices
                .iter()
                .filter(|(_, w)| *w != 0.)
                .map(|(s, _)| *s)
                .collect::<Vec<_>>();
            let quotes = sdk.call_method1("preview_quotes", (symbols,))?;
            let rules = json_to_py(py, &facts["trade_rules"])?;
            let mut inputs = Vec::new();
            let mut rejected = HashMap::new();
            for &(symbol, weight) in prices {
                let rule = rules
                    .bind(py)
                    .call_method1("get", (symbol, PyDict::new(py)))?;
                if facts["target_mode"] == "quantity" {
                    rule.set_item("sizing_mode", "quantity")?;
                }
                let quote = quotes.call_method1("get", (symbol,))?;
                let spec =
                    pricing.call_method1("pricing", (sdk, symbol, weight, &assets, quote, rule))?;
                if spec.is_instance(&pricing.getattr("Pricing")?)? {
                    let conversion = if spec.hasattr("conversion")? {
                        payload(&serialize.call1((spec.getattr("conversion")?,))?)?
                    } else {
                        Value::Null
                    };
                    inputs.push((symbol.to_owned(), weight, spec.extract()?, conversion));
                } else {
                    rejected.insert(symbol.to_owned(), payload(&serialize.call1((spec,))?)?);
                }
            }
            Ok((inputs, rejected))
        })
    }
}

#[pymethods]
impl Services {
    fn stock_auction(&self) -> PyResult<bool> {
        Ok(self.account()?.stock_auction())
    }
    fn stock_cancel_allowed(&self) -> PyResult<bool> {
        Ok(self.account()?.stock_cancel_allowed())
    }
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
        Ok(super::risk::Guard::primary(py,&*self.account()?)?.map(Py::into_any))
    }
    #[getter]
    fn native(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        Ok(Py::new(py,super::PyRisk(self.account()?.risk.native.clone()))?.into_any())
    }
    fn background(&self, py: Python<'_>, _config: &Bound<'_, PyAny>) -> PyResult<Lease> {
        let account = self.account()?;
        Lease::new(py,&account,None)
    }
    fn catalog(
        &self,
        py: Python<'_>,
        _config: &Bound<'_, PyAny>,
        check: Py<PyAny>,
    ) -> PyResult<Lease> {
        let account = self.account()?;
        Lease::new(py,&account,Some(check))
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
        self.1.observer(py)
    }
}
