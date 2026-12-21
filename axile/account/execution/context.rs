//! 算法通过执行腿提交意图，通过 runtime 访问同一账户。
use super::{
    algorithm::Run,
    engine::{PyCommand, PyOrderState, PyProgress, Request},
    price::PyPrice, feed::PyFeed,
    PyTrade,
};
use pyo3::{
    exceptions::{PyNotImplementedError, PyRuntimeError, PyValueError},
    prelude::*,
    types::PyDict,
};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Mutex,
};

#[pyclass(frozen, subclass, module = "axile.shared._native._trading")]
pub(super) struct Leg {
    run: Py<Run>,
    id: u64,
    #[pyo3(get)]
    symbol: String,
    #[pyo3(get)]
    params: Py<PyAny>,
    #[pyo3(get)]
    memory: Py<PyAny>,
    #[pyo3(get)]
    rules: Py<PyAny>,
    #[pyo3(get)]
    tick_size: Option<f64>,
    feed: Mutex<PyFeed>,
    active: AtomicBool,
}
impl Leg {
    fn check(&self) -> PyResult<()> {
        if !self.active.load(Ordering::Acquire) {
            return Err(PyRuntimeError::new_err("策略已退出"));
        }
        Ok(())
    }
    fn dispatcher<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        self.run
            .get()
            .owner
            .bind(py)
            .getattr("_callback_dispatcher")
    }
    pub fn close(slf: &Bound<'_, Self>) -> PyResult<()> {
        let leg = slf.get();
        leg.active.store(false, Ordering::Release);
        let dispatcher = leg.dispatcher(slf.py())?;
        dispatcher.call_method1(
            "unregister_price_callback",
            (slf.getattr("_quote")?, [&leg.symbol]),
        )?;
        if leg.feed.lock().unwrap().close() {
            dispatcher.call_method1("market_subscription", (&leg.symbol, slf.py().None()))?;
        }
        Ok(())
    }
    pub fn decision(&self, py: Python<'_>, ticket: u64) -> Option<Py<PyPrice>> {
        self.feed.lock().unwrap().decision(py, ticket)
    }
}

#[pymethods]
impl Leg {
    #[getter]
    fn runtime(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        self.run.get().owner.getattr(py, "runtime")
    }
    #[new]
    fn new(py: Python<'_>, run: Py<Run>, cmd: &PyCommand) -> PyResult<Self> {
        let id = cmd.0.leg;
        let symbol = cmd.0.symbol.clone();
        let strategy = run.get().strategy(py, &symbol)?;
        let feed = PyFeed::new(
            run.get().native.key.clone(),
            id,
            symbol.clone(),
            strategy.get_item("initial")?.extract()?,
        );
        Ok(Self {
            run,
            id,
            symbol,
            feed: Mutex::new(feed),
            active: true.into(),
            params: strategy.get_item("params")?.unbind(),
            memory: strategy.get_item("memory")?.unbind(),
            rules: strategy.get_item("rules")?.unbind(),
            tick_size: strategy.get_item("tick")?.extract()?,
        })
    }
    fn _invoke<'py>(slf: &Bound<'py, Self>) -> PyResult<Bound<'py, PyAny>> {
        let leg = slf.get();
        let py = slf.py();
        let run = leg.run.get();
        run.legs.bind(py).set_item(leg.id, slf)?;
        leg.dispatcher(py)?.call_method1(
            "register_price_callback",
            (slf.getattr("_quote")?, [&leg.symbol]),
        )?;
        run.strategy(py, &leg.symbol)?
            .get_item("function")?
            .call1((slf,))
    }
    fn _quote(&self, py: Python<'_>, data: Py<PyPrice>) -> PyResult<()> {
        let run = self.run.get();
        if self.active.load(Ordering::Acquire)
            && self
                .feed
                .lock()
                .unwrap()
                .quote(py, &mut *run.engine.try_borrow_mut(py)?, data)
        {
            self.run.call_method0(py, "signal")?;
        }
        Ok(())
    }
    fn _trade(&self, py: Python<'_>, trade: Py<PyAny>) -> PyResult<()> {
        if !self.active.load(Ordering::Acquire) {
            return Ok(());
        }
        let run = self.run.get();
        py.import("axile.brokers.replay_actions")?
            .call_method1("record_market_trade", (&run.owner, &self.symbol, &trade))?;
        if self
            .feed
            .lock()
            .unwrap()
            .trade(&mut *run.engine.try_borrow_mut(py)?, trade)
        {
            self.run.call_method0(py, "signal")?;
        }
        Ok(())
    }
    fn _market_trades(slf: &Bound<'_, Self>) -> PyResult<()> {
        let leg = slf.get();
        leg.check()?;
        let py = slf.py();
        let dispatcher = leg.dispatcher(py)?;
        if !dispatcher.hasattr("market_subscription")? {
            return Err(PyNotImplementedError::new_err(
                "该交易接口不提供逐笔市场成交",
            ));
        }
        if !leg.feed.lock().unwrap().open_market() {
            return Ok(());
        }
        let result = (|| {
            leg.run
                .get()
                .owner
                .bind(py)
                .getattr("broker")?
                .call_method1("require_market_trades", (&leg.symbol,))?;
            dispatcher
                .call_method1("market_subscription", (&leg.symbol, slf.getattr("_trade")?))?;
            Ok(())
        })();
        if result.is_err() {
            leg.feed.lock().unwrap().close_market();
        }
        result
    }
    fn _latest(&self, py: Python<'_>) -> PyResult<Option<Py<PyPrice>>> {
        self.check()?;
        let data = self.feed.lock().unwrap().latest(py);
        validate_quote(
            self.run.get().owner.bind(py),
            &self.symbol,
            data.as_ref(),
            "sizing",
        )?;
        Ok(data)
    }
    #[getter]
    fn market_volume(&self, py: Python<'_>) -> PyResult<f64> {
        self.check()?;
        let run = self.run.get();
        let volume = self
            .feed
            .lock()
            .unwrap()
            .volume(&mut *run.engine.try_borrow_mut(py)?);
        let (total, incremental) = match volume {
            Err(e) if e.is_instance_of::<PyValueError>(py) => {
                return Err(unavailable(py, &self.symbol, &e.value(py).to_string())?)
            }
            other => other?,
        };
        if incremental {
            let broker = run.owner.bind(py).getattr("broker")?;
            if broker.hasattr("require_market_trades")? {
                broker.call_method1("require_market_trades", (&self.symbol,))?;
            }
        }
        match total {
            Some(v) => Ok(v),
            None => Err(unavailable(
                py,
                &self.symbol,
                "市场成交量缺失或累计量已重置",
            )?),
        }
    }
    #[getter]
    fn now(&self) -> f64 {
        self.run.get().native.control.clock.monotonic()
    }
    fn progress(&self, py: Python<'_>) -> PyResult<PyProgress> {
        let r = self.run.get();
        r.engine
            .try_borrow(py)?
            .strategy_position(py, &r.native.key, self.id)
    }
    fn _orders(&self, py: Python<'_>) -> PyResult<Vec<u64>> {
        let r = self.run.get();
        r.engine
            .try_borrow(py)?
            .strategy_orders(py, &r.native.key, self.id)
    }
    fn _order(&self, py: Python<'_>, handle: u64) -> PyResult<PyOrderState> {
        let r = self.run.get();
        r.engine
            .try_borrow(py)?
            .strategy_order(py, &r.native.key, self.id, handle)
    }
    fn _trades(&self, py: Python<'_>, handle: Option<u64>) -> PyResult<Vec<PyTrade>> {
        let r = self.run.get();
        r.engine
            .try_borrow(py)?
            .strategy_trades(py, &r.native.key, self.id, handle)
    }
    fn _open_stream(&self) -> PyResult<u64> {
        self.check()?;
        Ok(self.feed.lock().unwrap().open_stream())
    }
    fn _close_stream(&self, id: u64) {
        self.feed.lock().unwrap().close_stream(id)
    }
    fn _pop_quote(&self, id: u64) -> Option<Py<PyPrice>> {
        self.feed.lock().unwrap().pop_quote(id)
    }
    fn _pop_trade(&self) -> Option<Py<PyAny>> {
        self.feed.lock().unwrap().pop_trade()
    }
    #[pyo3(signature=(kind,index,deadline,stream=None))]
    fn _wait_for<'py>(
        &self,
        py: Python<'py>,
        kind: &str,
        index: u64,
        deadline: Option<f64>,
        stream: Option<u64>,
    ) -> PyResult<Bound<'py, PyAny>> {
        self.check()?;
        let ticket = self.feed.lock().unwrap().watch(
            py,
            &mut *self.run.get().engine.try_borrow_mut(py)?,
            kind,
            index,
            deadline,
            stream,
        )?;
        Run::suspend(self.run.bind(py), ticket, self.id)
    }
    fn _request<'py>(
        &self,
        py: Python<'py>,
        kind: &str,
        handle: u64,
        q: Request,
        deadline: Option<f64>,
        quote: Option<Py<PyPrice>>,
    ) -> PyResult<(u64, Bound<'py, PyAny>)> {
        self.check()?;
        let ticket = self.feed.lock().unwrap().request(
            py,
            &mut *self.run.get().engine.try_borrow_mut(py)?,
            kind,
            handle,
            q,
            deadline,
            quote,
        )?;
        Ok((ticket, Run::suspend(self.run.bind(py), ticket, self.id)?))
    }
    fn _forget(&self, ticket: u64) {
        self.feed.lock().unwrap().forget(ticket)
    }
    fn _exercise<'py>(
        &self,
        py: Python<'py>,
        request: (String, u64, bool, f64),
        deadline: f64,
    ) -> PyResult<Bound<'py, PyAny>> {
        self.check()?;
        let r = self.run.get();
        let ticket = r
            .engine
            .try_borrow_mut(py)?
            .request_exercise(py, &r.native.key, self.id, request, deadline)?;
        Run::suspend(self.run.bind(py), ticket, self.id)
    }
}
fn unavailable(py: Python<'_>, symbol: &str, message: &str) -> PyResult<PyErr> {
    Ok(PyErr::from_value(
        py.import("axile.shared.market_data_validation")?
            .call_method1("MarketDataUnavailableError", (symbol, message))?,
    ))
}
pub(super) fn validate_quote(
    owner: &Bound<'_, PyAny>,
    symbol: &str,
    quote: Option<&Py<PyPrice>>,
    purpose: &str,
) -> PyResult<()> {
    let py = owner.py();
    let kw = PyDict::new(py);
    kw.set_item("symbol", symbol)?;
    kw.set_item("purpose", purpose)?;
    let error = py
        .import("axile.shared.market_data_validation")?
        .call_method("quote_error", (owner, quote), Some(&kw))?;
    if !error.is_none() {
        return Err(unavailable(py, symbol, &error.extract::<String>()?)?);
    }
    Ok(())
}
