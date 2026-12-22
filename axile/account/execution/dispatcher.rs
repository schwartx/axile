//! 每个连接一份订阅。按注册顺序合并全市场和指定标的回调，分发期间可退订。
use super::context::Leg;
use crate::runtime::price::PyPrice;
use pyo3::{
    class::{PyTraverseError, PyVisit},
    exceptions::PyException,
    prelude::*,
    types::{PyDict, PyWeakrefMethods, PyWeakrefReference},
};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

enum Target {
    Leg(Py<PyWeakrefReference>),
    Callback(Py<PyAny>),
}

struct Subscription {
    symbols: HashSet<String>,
    target: Target,
}

type Batch = Arc<Vec<Arc<Subscription>>>;

#[derive(Default)]
#[pyclass(subclass, module = "axile.shared._native._trading")]
pub(super) struct CallbackDispatcher {
    subscriptions: Vec<Arc<Subscription>>,
    global: Batch,
    by_symbol: HashMap<String, Batch>,
    received: u64,
}

impl CallbackDispatcher {
    fn add(&mut self, symbols: HashSet<String>, target: Target) {
        let item = Arc::new(Subscription { symbols, target });
        if item.symbols.is_empty() {
            Arc::make_mut(&mut self.global).push(item.clone());
            for batch in self.by_symbol.values_mut() {
                Arc::make_mut(batch).push(item.clone());
            }
        } else {
            for symbol in &item.symbols {
                let batch = self
                    .by_symbol
                    .entry(symbol.clone())
                    .or_insert_with(|| self.global.clone());
                Arc::make_mut(batch).push(item.clone());
            }
        }
        self.subscriptions.push(item);
    }

    fn remove(&mut self, index: usize) {
        let item = self.subscriptions.remove(index);
        let keep = |other: &Arc<Subscription>| !Arc::ptr_eq(other, &item);
        if item.symbols.is_empty() {
            Arc::make_mut(&mut self.global).retain(keep);
            for batch in self.by_symbol.values_mut() {
                Arc::make_mut(batch).retain(keep);
            }
        } else {
            for symbol in &item.symbols {
                let batch = self.by_symbol.get_mut(symbol).unwrap();
                Arc::make_mut(batch).retain(keep);
                if batch.len() == self.global.len() {
                    self.by_symbol.remove(symbol);
                }
            }
        }
    }

    pub(super) fn subscribe(&mut self, symbol: &str, leg: &Bound<'_, Leg>) -> PyResult<()> {
        let weak = PyWeakrefReference::new(leg.as_any())?;
        self.add(
            HashSet::from([symbol.to_owned()]),
            Target::Leg(weak.unbind()),
        );
        Ok(())
    }

    pub(super) fn unsubscribe(&mut self, leg: &Bound<'_, Leg>) {
        let index = self.subscriptions.iter().position(|item| {
            matches!(&item.target, Target::Leg(weak) if weak.bind(leg.py()).upgrade().is_some_and(|obj| obj.is(leg)))
        });
        if let Some(index) = index {
            self.remove(index);
        }
    }

    fn find(
        &self,
        callback: &Bound<'_, PyAny>,
        symbols: &HashSet<String>,
    ) -> PyResult<Option<usize>> {
        for (i, item) in self.subscriptions.iter().enumerate() {
            if let Target::Callback(other) = &item.target {
                let other = other.bind(callback.py());
                if item.symbols == *symbols && (other.is(callback) || other.eq(callback)?) {
                    return Ok(Some(i));
                }
            }
        }
        Ok(None)
    }
}

fn symbols_of(symbols: Option<&Bound<'_, PyAny>>) -> PyResult<HashSet<String>> {
    let Some(symbols) = symbols else {
        return Ok(HashSet::new());
    };
    let mut names = HashSet::new();
    for name in symbols.try_iter()? {
        let name = name?;
        if name.is_truthy()? {
            names.insert(name.extract()?);
        }
    }
    Ok(names)
}

#[pymethods]
impl CallbackDispatcher {
    #[new]
    fn new() -> Self {
        Self::default()
    }

    #[pyo3(signature = (callback, symbols=None))]
    fn register_price_callback(
        slf: &Bound<'_, Self>,
        callback: &Bound<'_, PyAny>,
        symbols: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<()> {
        let symbols = symbols_of(symbols)?;
        let mut state = slf.try_borrow_mut()?;
        if state.find(callback, &symbols)?.is_none() {
            state.add(symbols, Target::Callback(callback.clone().unbind()));
        }
        Ok(())
    }

    #[pyo3(signature = (callback, symbols=None))]
    fn unregister_price_callback(
        slf: &Bound<'_, Self>,
        callback: &Bound<'_, PyAny>,
        symbols: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<()> {
        let symbols = symbols_of(symbols)?;
        let mut state = slf.try_borrow_mut()?;
        if let Some(i) = state.find(callback, &symbols)? {
            state.remove(i);
        }
        Ok(())
    }

    fn dispatch_price_data(slf: &Bound<'_, Self>, price_data: &Bound<'_, PyPrice>) -> PyResult<()> {
        let py = slf.py();
        let batch = {
            let mut state = slf.try_borrow_mut()?;
            state.received += 1;
            state
                .by_symbol
                .get(&price_data.get().row.0)
                .unwrap_or(&state.global)
                .clone()
        };
        for item in batch.iter() {
            match &item.target {
                Target::Leg(weak) => {
                    if let Some(leg) = weak.bind(py).upgrade_as::<Leg>()? {
                        leg.get().quote(price_data);
                    }
                }
                Target::Callback(callback) => {
                    if let Err(err) = callback.call1(py, (price_data,)) {
                        if !err.is_instance_of::<PyException>(py) {
                            return Err(err);
                        }
                        let kw = PyDict::new(py);
                        kw.set_item("exception", err.value(py))?;
                        py.import("loguru")?
                            .getattr("logger")?
                            .call_method("opt", (), Some(&kw))?
                            .call_method1("error", ("回调执行失败",))?;
                    }
                }
            }
        }
        Ok(())
    }

    fn get_callback_count(&self) -> HashMap<&'static str, usize> {
        HashMap::from([("price_callbacks", self.subscriptions.len())])
    }

    fn get_stats(&self) -> HashMap<&'static str, u64> {
        HashMap::from([("price_updates_received", self.received)])
    }

    fn clear_all_callbacks(&mut self) {
        self.subscriptions.clear();
        self.by_symbol.clear();
        self.global = Batch::default();
    }

    fn __traverse__(&self, visit: PyVisit<'_>) -> Result<(), PyTraverseError> {
        for item in &self.subscriptions {
            match &item.target {
                Target::Callback(callback) => visit.call(callback)?,
                Target::Leg(weak) => visit.call(weak)?,
            }
        }
        Ok(())
    }

    fn __clear__(&mut self) {
        self.clear_all_callbacks();
    }
}
