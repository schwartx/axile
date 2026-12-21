use super::{
    catalog::Instruments,
    codec::payload,
    ledger::{assets::PyAssets, facts::{PyOrder, PyTrade}},
    pb, Error, Result,
};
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
    sync::OnceLock,
};

pub(crate) struct Broker {
    pub(super) plugin: Py<PyAny>,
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
    pub fn new(plugin: Py<PyAny>) -> Self {
        Self {
            plugin,
            catalog: OnceLock::new(),
        }
    }

    pub(super) fn call<T>(&self, f: impl FnOnce(&Bound<'_, PyAny>) -> PyResult<T>) -> Result<T> {
        Ok(Python::attach(|py| f(self.plugin.bind(py)))?)
    }
}
impl Broker {
    pub(super) fn portfolio(&self, code: &str, key: &str, settings: &Value) -> Result<Value> {
        self.call(|sdk| {
            payload(&sdk.call_method1("portfolio", (code, key, json_to_py(sdk.py(), settings)?))?)
        })
    }
    pub(super) fn preview(&self, code: &str, settings: &Value) -> Result<Value> {
        self.call(|sdk| {
            payload(&sdk.call_method1(
                "portfolio",
                (code, sdk.py().None(), json_to_py(sdk.py(), settings)?),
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
        self.call(|sdk| sdk.call_method0("login").map(drop))
    }
    pub(super) fn create(&self) -> Result<()> {
        self.call(|sdk| sdk.call_method0("create").map(drop))
    }
    pub(super) fn connect(&self) -> Result<()> {
        self.call(|sdk| sdk.call_method0("connect").map(drop))
    }
    pub(super) fn connected(&self) -> Result<bool> {
        self.call(|sdk| {
            sdk.getattr("broker")?
                .call_method0("is_connected")?
                .extract()
        })
    }
    pub(super) fn close(&self) -> Result<()> {
        self.call(|sdk| sdk.call_method0("close").map(drop))
    }
    pub(super) fn revision(&self) -> Result<Option<(u64, bool)>> {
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
    pub(super) fn progress(&self, connected: bool) -> Result<Progress> {
        self.call(|sdk| {
            Ok(Progress(
                sdk.call_method1("progress", (connected,))?.unbind(),
            ))
        })
    }
    pub(super) fn step(&self, name: &str, status: &str, details: &Value) -> Result<()> {
        self.call(|sdk| {
            sdk.getattr("broker")?
                .getattr("connection")?
                .call_method1("step", (name, status, json_to_py(sdk.py(), details)?))?;
            Ok(())
        })
    }
    pub(super) fn market_status(&self) -> Result<Option<String>> {
        self.call(|sdk| sdk.call_method0("market_status")?.extract())
    }
    pub(super) fn estimate(&self, subscribed: bool) -> Result<Value> {
        self.call(|sdk| payload(&sdk.call_method1("estimate", (subscribed,))?))
    }
    pub(super) fn canonical(&self, symbol: &str) -> Result<String> {
        self.call(|sdk| sdk.call_method1("canonical", (symbol,))?.extract())
    }
    pub(super) fn initial_assets(
        &self, key: &str, positions: bool, quantity: bool,
    ) -> Result<(Value, Py<PyAssets>)> {
        self.call(|sdk| {
            let assets = sdk.call_method1("initial_assets", (key, positions, quantity))?;
            Ok((payload(&assets)?, assets.extract()?))
        })
    }

    pub(super) fn assets(&self) -> Result<Value> {
        self.call(|sdk| payload(&sdk.call_method0("assets")?))
    }
    pub(super) fn cash_flows(&self) -> Result<Value> {
        self.call(|sdk| payload(&sdk.call_method0("cash_flows")?))
    }
    pub(super) fn income(&self, day: &str) -> Result<Vec<pb::Income>> {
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
    pub(super) fn signal_parameters(&self, symbols: Vec<String>) -> Result<Value> {
        self.call(|sdk| payload(&sdk.call_method1("signal_parameters", (symbols,))?))
    }
    pub(super) fn margin_rates(&self, symbol: &str) -> Result<Value> {
        self.call(|sdk| payload(&sdk.call_method1("margin_rates", (symbol,))?))
    }
    pub(super) fn signal_rates(&self, symbol: &str) -> Result<Value> {
        self.call(|sdk| payload(&sdk.call_method1("signal_rates", (symbol,))?))
    }
    pub(super) fn commission_rates(&self, symbol: &str) -> Result<Value> {
        self.call(|sdk| payload(&sdk.call_method1("commission_rates", (symbol,))?))
    }
    pub(super) fn statement(&self, day: &str) -> Result<Value> {
        self.call(|sdk| payload(&sdk.call_method1("statement", (day,))?))
    }
    pub(super) fn valuation_quote(&self, symbol: &str) -> Result<Value> {
        self.call(|sdk| payload(&sdk.call_method1("valuation_quote", (symbol,))?))
    }
    pub(super) fn product_instruments(&self, symbols: Vec<String>) -> Result<Vec<pb::Instrument>> {
        self.call(|sdk| sdk.call_method1("product_instruments", (symbols,))?.extract())
    }
    pub(super) fn validate_cancel(&self, key: &Key) -> Result<()> {
        self.call(|sdk| {
            sdk.call_method1("validate_cancel", (&key.0, &key.1))
                .map(drop)
        })
    }
    pub(super) fn cancel(&self, key: &Key, event: &str) -> Result<bool> {
        self.call(|sdk| super::execution::orders::manual_cancel(sdk, key, event))
    }
    pub(super) fn refresh_orders(&self) -> Result<()> {
        self.call(|sdk| {
            sdk.call_method0("refresh_orders")?;
            Ok(())
        })
    }
    pub(super) fn reconcile_order(&self, key: &Key) -> Result<()> {
        self.call(|sdk| {
            sdk.call_method1("reconcile_order", (&key.0, &key.1))?;
            Ok(())
        })
    }
    pub(super) fn recent_orders(&self, symbol: Option<&str>) -> Result<Vec<OrderRow>> {
        self.call(|sdk| {
            sdk.call_method1("recent_orders", (symbol,))?
                .try_iter()?
                .map(|row| Ok(row?.cast::<PyOrder>()?.get().row.clone()))
                .collect()
        })
    }
    pub(super) fn recent_trades(&self, symbol: Option<&str>) -> Result<Vec<TradeRow>> {
        self.call(|sdk| {
            sdk.call_method1("recent_trades", (symbol,))?
                .try_iter()?
                .map(|row| Ok(row?.cast::<PyTrade>()?.get().row.clone()))
                .collect()
        })
    }
    pub(super) fn repair_trades(&self) -> Result<Vec<Value>> {
        self.call(|sdk| {
            sdk.call_method0("repair_trades")?
                .try_iter()?
                .map(|row| payload(&row?))
                .collect()
        })
    }
    pub(super) fn history_prices(&self, symbol: &str, closes: Vec<i64>) -> Result<HashMap<i64, f64>> {
        self.call(|sdk| {
            sdk.call_method1("history_prices", (symbol, closes))?
                .extract()
        })
    }
    pub(super) fn history_trades(&self, orders: &[Value]) -> Result<Vec<Value>> {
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
    pub(super) fn split_positions(&self) -> Result<bool> {
        self.call(|sdk| sdk.call_method0("split_positions")?.extract())
    }
    pub(super) fn account_mark(&self) -> Result<Value> {
        self.call(|sdk| payload(&sdk.getattr("broker")?.getattr("account_mark")?))
    }
    pub(super) fn resolve_symbols(&self, facts: &mut Value, key: Option<&str>) -> Result<()> {
        self.call(|sdk| {
            let broker: String = sdk.getattr("broker_type")?.extract()?;
            let session = sdk.getattr("session_kind")?;
            let futures = session.eq("cn_futures")?;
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
            } else if session.eq("cn_stock")? {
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

    pub(super) fn sizing_inputs(
        &self,
        assets: BasisRow,
        prices: &[(&str, f64)],
        facts: &Value,
    ) -> Result<Prices> {
        self.call(|sdk| {
            let py = sdk.py();
            let pricing = py.import("axile.shared.pricing")?;
            let serialize = py
                .import("axile.shared.serialization")?
                .getattr("to_payload")?;
            let assets = Bound::new(py, PyAssets::view(py, assets)?)?;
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

