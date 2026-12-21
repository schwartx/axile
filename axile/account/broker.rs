use super::{
    catalog::Instruments,
    codec::payload,
    ledger::{
        assets::PyAssets,
        facts::{PyOrder, PyTrade},
    },
    pb, Error, Result,
};
use axile_accounting::engine::{Action, Cleanup};
use axile_accounting::sizing::Specification;
use axile_accounting::{
    activity::{OrderRow, TradeRow},
    assets::BasisRow,
    resident::Key,
};
use axile_storage::python::json_to_py;
use pyo3::{prelude::*, types::PyDict};
use serde_json::Value;
use std::{
    collections::HashMap,
    sync::{Mutex, OnceLock},
};

pub(crate) struct Broker {
    pub(super) runtime: OnceLock<Py<PyAny>>,
    pub(super) ledger: Py<PyAny>,
    session: Mutex<Option<Py<PyAny>>>,
    pub(super) catalog: OnceLock<Py<Instruments>>,
}

pub(crate) struct Progress(Py<PyAny>);
impl Progress {
    pub(super) fn finish(&self, issue: Option<&Error>) -> Result<()> {
        Python::attach(|py| {
            let args = issue.map(|e| json_to_py(py, &e.details)).transpose()?;
            self.0.call1(py, (args,))?;
            Ok(())
        })
    }
}

pub(crate) type Prices = (
    Vec<(String, f64, Specification, Value)>,
    HashMap<String, Value>,
);

impl Broker {
    pub fn new(ledger: Py<PyAny>) -> Self {
        Self {
            ledger,
            runtime: OnceLock::new(),
            session: Mutex::new(None),
            catalog: OnceLock::new(),
        }
    }

    pub(super) fn current(&self, py: Python<'_>) -> Option<Py<PyAny>> {
        self.session
            .lock()
            .unwrap()
            .as_ref()
            .map(|s| s.clone_ref(py))
    }

    fn call<T>(&self, f: impl FnOnce(&Bound<'_, PyAny>) -> PyResult<T>) -> Result<T> {
        Python::attach(|py| {
            let session = self
                .current(py)
                .ok_or_else(|| Error::unavailable("交易账户未连接"))?;
            Ok(f(session.bind(py))?)
        })
    }

    fn account<T>(&self, f: impl FnOnce(&Bound<'_, PyAny>) -> PyResult<T>) -> Result<T> {
        Ok(Python::attach(|py| {
            f(self.runtime.get().unwrap().bind(py))
        })?)
    }

    pub(super) fn portfolio(
        &self,
        code: &str,
        key: Option<&str>,
        settings: &Value,
    ) -> Result<Value> {
        self.account(|runtime| {
            let py = runtime.py();
            payload(&py.import("axile.shared.portfolio_runner")?.call_method1(
                "run_account_portfolio",
                (runtime, code, key, json_to_py(py, settings)?),
            )?)
        })
    }
    pub(super) fn fetch(&self, request: pb::InstrumentsRequest) -> Result<pb::Instruments> {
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
                rows: rows.extract(py)?,
            })
        })
    }
    pub(super) fn login(&self) -> Result<()> {
        self.account(|rt| {
            rt.py()
                .import("axile.brokers.registry")?
                .call_method1("login", (rt,))
                .map(drop)
        })
    }
    pub(super) fn create(&self) -> Result<()> {
        self.account(|rt| {
            let broker = rt
                .py()
                .import("axile.brokers.registry")?
                .call_method1("create", (rt,))?;
            broker.setattr("quotes", rt.getattr("quotes")?)?;
            *self.session.lock().unwrap() = Some(broker.clone().unbind());
            broker.call_method1("bind_account_runtime", (rt,))?;
            Ok(())
        })
    }
    pub(super) fn connect(&self) -> Result<()> {
        self.call(|broker| broker.call_method0("connect_account").map(drop))
    }
    pub(super) fn connected(&self) -> Result<bool> {
        self.call(|broker| broker.call_method0("is_connected")?.extract())
    }
    pub(super) fn close(&self) -> Result<()> {
        self.account(|rt| {
            let session = self.session.lock().unwrap().take();
            if let Some(broker) = session {
                rt.call_method0("_reset_quotes")?;
                broker.call_method0(rt.py(), "release_account")?;
            }
            Ok(())
        })
    }
    pub(super) fn revision(&self) -> Result<Option<(u64, bool)>> {
        self.account(|rt| {
            let Some(broker) = self.current(rt.py()) else {
                return Ok(None);
            };
            let broker = broker.bind(rt.py());
            Ok(Some((
                broker.call_method0("connection_revision")?.extract()?,
                broker
                    .call_method0("connection_recovery_in_progress")?
                    .extract()?,
            )))
        })
    }
    pub(super) fn progress(&self, connected: bool) -> Result<Progress> {
        self.account(|rt| {
            Ok(Progress(
                rt.py()
                    .import("axile.brokers.connection_progress")?
                    .call_method1("begin_progress", (rt, connected))?
                    .unbind(),
            ))
        })
    }
    pub(super) fn step(&self, name: &str, status: &str, details: &Value) -> Result<()> {
        self.call(|broker| {
            broker
                .getattr("connection")?
                .call_method1("step", (name, status, json_to_py(broker.py(), details)?))?;
            Ok(())
        })
    }
    pub(super) fn market_status(&self) -> Result<Option<String>> {
        self.account(|rt| match self.current(rt.py()) {
            Some(b) => b.call_method0(rt.py(), "market_status")?.extract(rt.py()),
            None => Ok(None),
        })
    }
    pub(super) fn estimate(&self, subscribed: bool) -> Result<Value> {
        self.account(|rt| match self.current(rt.py()) {
            Some(b) => payload(&b.bind(rt.py()).call_method1("estimate", (subscribed,))?),
            None => Ok(Value::Null),
        })
    }
    pub(super) fn canonical(&self, symbol: &str) -> Result<String> {
        self.account(|rt| {
            rt.getattr("plugin")?
                .call_method1("canonicalize_symbol", (symbol,))?
                .extract()
        })
    }
    pub(super) fn initial_assets(
        &self,
        key: &str,
        positions: bool,
        quantity: bool,
    ) -> Result<(Value, Py<PyAssets>)> {
        self.call(|broker| {
            let assets = broker.call_method1("initial_assets", (key, positions, quantity))?;
            Ok((payload(&assets)?, assets.extract()?))
        })
    }

    pub(super) fn assets(&self) -> Result<Value> {
        self.call(|broker| payload(&broker.call_method0("read_assets")?))
    }
    pub(super) fn cash_flows(&self) -> Result<Value> {
        self.call(|broker| payload(&broker.call_method0("cash_flows")?))
    }
    pub(super) fn income(&self, day: &str) -> Result<Vec<pb::Income>> {
        self.call(|broker| {
            broker
                .call_method1("income", (day,))?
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
    pub(super) fn signal_parameters(&self, symbols: Vec<String>) -> Result<Value> {
        self.call(|broker| payload(&broker.call_method1("signal_parameters", (symbols,))?))
    }
    pub(super) fn margin_rates(&self, symbol: &str) -> Result<Value> {
        self.call(|broker| payload(&broker.call_method1("margin_rates", (symbol,))?))
    }
    pub(super) fn signal_rates(&self, symbol: &str) -> Result<Value> {
        self.call(|broker| payload(&broker.call_method1("signal_rates", (symbol,))?))
    }
    pub(super) fn commission_rates(&self, symbol: &str) -> Result<Value> {
        self.call(|broker| payload(&broker.call_method1("commission_rates", (symbol,))?))
    }
    pub(super) fn statement(&self, day: &str) -> Result<Value> {
        self.call(|broker| payload(&broker.call_method1("statement", (day,))?))
    }
    pub(super) fn valuation_quote(&self, symbol: &str) -> Result<Value> {
        self.call(|broker| payload(&broker.call_method1("valuation_quote", (symbol,))?))
    }
    pub(super) fn product_instruments(&self, symbols: Vec<String>) -> Result<Vec<pb::Instrument>> {
        self.call(|broker| {
            broker
                .call_method1("product_instruments", (symbols,))?
                .extract()
        })
    }
    pub(super) fn validate_cancel(&self, key: &Key) -> Result<()> {
        self.account(|rt| super::execution::orders::validate_cancel(rt, key))
    }
    pub(super) fn cancel(&self, key: &Key, event: &str) -> Result<bool> {
        self.account(|broker| super::execution::orders::manual_cancel(broker, key, event))
    }
    pub(super) fn refresh_orders(&self) -> Result<()> {
        self.call(|broker| {
            broker.call_method0("refresh_orders")?;
            Ok(())
        })
    }
    pub(super) fn reconcile_order(&self, key: &Key) -> Result<()> {
        self.call(|broker| {
            broker.call_method1("reconcile_order", (&key.0, &key.1))?;
            Ok(())
        })
    }
    pub(super) fn recent_orders(&self, symbol: Option<&str>) -> Result<Vec<OrderRow>> {
        self.call(|broker| {
            broker
                .call_method1("recent_orders", (symbol,))?
                .try_iter()?
                .map(|row| Ok(row?.cast::<PyOrder>()?.get().row.clone()))
                .collect()
        })
    }
    pub(super) fn recent_trades(&self, symbol: Option<&str>) -> Result<Vec<TradeRow>> {
        self.call(|broker| {
            broker
                .call_method1("recent_trades", (symbol,))?
                .try_iter()?
                .map(|row| Ok(row?.cast::<PyTrade>()?.get().row.clone()))
                .collect()
        })
    }
    pub(super) fn repair_trades(&self) -> Result<Vec<Value>> {
        self.call(|broker| {
            broker
                .call_method0("repair_trades")?
                .try_iter()?
                .map(|row| payload(&row?))
                .collect()
        })
    }
    pub(super) fn history_prices(
        &self,
        symbol: &str,
        closes: Vec<i64>,
    ) -> Result<HashMap<i64, f64>> {
        self.account(|broker| {
            broker
                .py()
                .import("axile.brokers.registry")?
                .call_method1("history_prices", (broker, symbol, closes))?
                .extract()
        })
    }
    pub(super) fn history_trades(&self, orders: &[Value]) -> Result<Vec<Value>> {
        self.account(|broker| {
            broker
                .py()
                .import("axile.brokers.registry")?
                .call_method1(
                    "history_trades",
                    (
                        broker,
                        json_to_py(broker.py(), &Value::Array(orders.to_vec()))?,
                    ),
                )?
                .try_iter()?
                .map(|row| payload(&row?))
                .collect()
        })
    }
    pub(super) fn split_positions(&self) -> Result<bool> {
        self.call(|broker| broker.call_method0("split_positions")?.extract())
    }
    pub(super) fn account_mark(&self) -> Result<Value> {
        self.call(|broker| payload(&broker.getattr("account_mark")?))
    }
    pub(super) fn resolve_symbols(&self, facts: &mut Value) -> Result<bool> {
        self.call(|broker| {
            let py = broker.py();
            let fields = PyDict::new(py);
            for name in ["curr_target", "last_target", "trade_rules"] {
                if facts[name].is_null() {
                    facts[name] = serde_json::json!({});
                }
                fields.set_item(name, json_to_py(py, &facts[name])?)?;
            }
            for name in [
                "forbidden_symbols",
                "risk_symbols",
                "portfolio_closed_symbols",
            ] {
                if facts[name].is_null() {
                    facts[name] = serde_json::json!([]);
                }
                fields.set_item(name, json_to_py(py, &facts[name])?)?;
            }
            let product_controls = broker
                .call_method1("resolve_symbols", (&fields,))?
                .extract()?;
            for (name, value) in fields.iter() {
                facts[name.extract::<&str>()?] = payload(&value)?;
            }
            Ok(product_controls)
        })
    }

    pub(super) fn sizing_inputs(
        &self,
        assets: BasisRow,
        prices: &[(&str, f64)],
        facts: &Value,
    ) -> Result<Prices> {
        self.call(|broker| {
            let py = broker.py();
            let pricing = py.import("axile.shared.pricing")?;
            let serialize = py
                .import("axile.shared.serialization")?
                .getattr("to_payload")?;
            let assets = Bound::new(py, PyAssets::view(py, assets)?)?;
            let candidates: Vec<_> = prices.iter().map(|row| row.0).collect();
            broker.call_method1("prepare_trade_symbols", (candidates,))?;
            let symbols = prices
                .iter()
                .filter(|(_, w)| *w != 0.)
                .map(|(s, _)| *s)
                .collect::<Vec<_>>();
            let quotes = if symbols.is_empty() {
                PyDict::new(py).into_any()
            } else {
                broker.call_method1("read_quotes", (symbols,))?
            };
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
                let spec = pricing.call_method1(
                    "pricing",
                    (
                        broker.getattr("account")?,
                        symbol,
                        weight,
                        &assets,
                        quote,
                        rule,
                    ),
                )?;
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

pub(super) fn query(
    owner: &Bound<'_, PyAny>,
    action: &Action,
    ticket: Option<u64>,
) -> PyResult<()> {
    let broker = owner.getattr("broker")?;
    match action {
        Action::QueryOrders => {
            broker.call_method1("refresh_orders", (owner.py().None(), ticket))?
        }
        Action::Reconcile((s, id)) => broker.call_method1("reconcile_order", (s, id, ticket))?,
        Action::Trades((s, id)) => broker.call_method1("repair_order_trades", (s, id, ticket))?,
        Action::Cleanup(Cleanup::Query(s)) => broker.call_method1("refresh_orders", (s,))?,
        Action::Cleanup(Cleanup::Reconcile((s, id))) => {
            broker.call_method1("reconcile_order", (s, id))?
        }
        _ => unreachable!(),
    };
    Ok(())
}
