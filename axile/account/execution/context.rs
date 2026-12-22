//! 算法通过执行腿提交意图，通过 runtime 访问同一账户。
use super::{
    dispatcher::CallbackDispatcher,
    driver::Run,
    engine::{PyCommand, PyOrderState, PyProgress},
    feed::Feed,
    price::PyPrice,
    PyTrade,
};
use axile_accounting::engine::{Condition, Intent};
use pyo3::{
    exceptions::{PyNotImplementedError, PyRuntimeError, PyValueError},
    prelude::*,
    types::{PyDict, PyString},
};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Mutex,
};

#[pyclass(frozen, get_all, module = "axile.shared._native._trading")]
pub(super) struct StockSession {
    phase: Py<PyString>,
    trading_day: Py<PyAny>,
}

#[pyclass(frozen, subclass, weakref, module = "axile.shared._native._trading")]
pub(super) struct Leg {
    run: Py<Run>,
    function: Py<PyAny>,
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
    dispatcher: Py<CallbackDispatcher>,
    feed: Mutex<Feed>,
    active: AtomicBool,
}
type Request = (Option<f64>, f64, bool, bool);

impl Leg {
    fn wait<'py>(&self, py: Python<'py>, deadline: Option<f64>, condition: impl FnOnce(&Feed) -> Condition) -> PyResult<Bound<'py, PyAny>> {
        self.check()?;
        let engine = &self.run.get().engine;
        // 检查未读行情和登记等待共用锁，避免漏掉唤醒。
        let ticket = {
            let feed = self.feed.lock().unwrap();
            let condition = condition(&feed);
            engine.driver().watch(&mut engine.ledger.lock(), &self.run.get().key, self.id, condition, deadline)
                .map_err(super::ledger::error)?
        };
        Run::suspend(self.run.bind(py), ticket, self.id)
    }
    fn request<'py>(&self, py: Python<'py>, intent: Intent, deadline: Option<f64>, quote: Option<Py<PyPrice>>) -> PyResult<(u64, Bound<'py, PyAny>)> {
        self.check()?;
        let ticket = self.feed.lock().unwrap().request(&self.run.get().engine, intent, deadline, quote)?;
        Ok((ticket, Run::suspend(self.run.bind(py), ticket, self.id)?))
    }

    fn check(&self) -> PyResult<()> {
        if !self.active.load(Ordering::Acquire) {
            return Err(PyRuntimeError::new_err("策略已退出"));
        }
        Ok(())
    }
    pub(super) fn quote(&self, data: &Bound<'_, PyPrice>) {
        let run = self.run.get();
        if self.active.load(Ordering::Acquire)
            && self.feed.lock().unwrap().quote(&run.engine, data)
        {
            run.control.wake.notify_one();
        }
    }
    pub fn close(slf: &Bound<'_, Self>) -> PyResult<()> {
        let leg = slf.get();
        leg.active.store(false, Ordering::Release);
        let dispatcher = leg.dispatcher.bind(slf.py());
        dispatcher.try_borrow_mut()?.unsubscribe(slf);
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
    /// 股票调仓开始时的交易阶段和交易日，同轮执行共享。
    #[getter]
    fn stock_session(&self, py: Python<'_>) -> PyResult<Option<Py<StockSession>>> {
        let run = self.run.get();
        let snapshot = &run.inputs.stock_session;
        if snapshot.is_null() {
            return Ok(None);
        }
        let session = run.stock_session.get_or_try_init(py, || {
            let day = py
                .import("datetime")?
                .getattr("date")?
                .call_method1("fromisoformat", (snapshot["trading_day"].as_str().unwrap(),))?;
            Py::new(
                py,
                StockSession {
                    phase: PyString::new(py, snapshot["phase"].as_str().unwrap()).unbind(),
                    trading_day: day.unbind(),
                },
            )
        })?;
        Ok(Some(session.clone_ref(py)))
    }
    #[new]
    fn new(py: Python<'_>, run: Py<Run>, cmd: &PyCommand) -> PyResult<Self> {
        let id = cmd.0.leg;
        let symbol = cmd.0.symbol.clone();
        let dispatcher = run.get().owner.bind(py).getattr("_callback_dispatcher")?
            .cast_into::<CallbackDispatcher>()?.unbind();
        let strategies = run.get().strategies.lock().unwrap();
        let strategy = strategies
            .get(&symbol)
            .ok_or_else(|| PyRuntimeError::new_err("品种未完成规划"))?;
        let algorithm = strategy
            .algorithm
            .as_ref()
            .ok_or_else(|| PyRuntimeError::new_err("品种未配置执行算法"))?;
        let feed = Feed::new(
            run.get().key.clone(),
            id,
            symbol.clone(),
            run.get().engine.quotes.clone(),
        );
        Ok(Self {
            run: run.clone_ref(py),
            function: algorithm.function.clone_ref(py),
            id,
            symbol,
            dispatcher,
            feed: Mutex::new(feed),
            active: true.into(),
            params: algorithm.params.clone_ref(py),
            memory: strategy.memory.clone_ref(py).into_any(),
            rules: strategy.rules.clone_ref(py),
            tick_size: strategy.tick,
        })
    }
    fn _invoke<'py>(slf: &Bound<'py, Self>) -> PyResult<Bound<'py, PyAny>> {
        let leg = slf.get();
        let py = slf.py();
        let run = leg.run.get();
        run.legs
            .lock()
            .unwrap()
            .insert(leg.id, slf.clone().unbind());
        leg.dispatcher.try_borrow_mut(py)?.subscribe(&leg.symbol, slf)?;
        leg.function.bind(py).call1((slf,))
    }
    fn _trade(&self, py: Python<'_>, trade: Py<PyAny>) -> PyResult<()> {
        if !self.active.load(Ordering::Acquire) {
            return Ok(());
        }
        let run = self.run.get();
        py.import("axile.brokers.replay_actions")?
            .call_method1("record_market_trade", (&run.owner, &self.symbol, &trade))?;
        if self.feed.lock().unwrap().trade(&run.engine, trade) {
            run.control.wake.notify_one();
        }
        Ok(())
    }
    fn _market_trades(slf: &Bound<'_, Self>) -> PyResult<()> {
        let leg = slf.get();
        leg.check()?;
        let py = slf.py();
        let dispatcher = leg.dispatcher.bind(py);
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
        let volume = self.feed.lock().unwrap().volume(py, &run.engine);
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
        self.run.get().control.clock.monotonic()
    }
    fn progress(&self) -> PyResult<PyProgress> {
        let r = self.run.get();
        r.engine.strategy_position(&r.key, self.id)
    }
    fn _orders(&self) -> PyResult<Vec<u64>> {
        let r = self.run.get();
        r.engine.strategy_orders(&r.key, self.id)
    }
    fn _order(&self, handle: u64) -> PyResult<PyOrderState> {
        let r = self.run.get();
        r.engine.strategy_order(&r.key, self.id, handle)
    }
    fn _trades(&self, handle: Option<u64>) -> PyResult<Vec<PyTrade>> {
        let r = self.run.get();
        r.engine.strategy_trades(&r.key, self.id, handle)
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
    fn _wait_until<'py>(&self, py: Python<'py>, deadline: f64) -> PyResult<Bound<'py, PyAny>> {
        self.wait(py, Some(deadline), |_| Condition::Until)
    }
    fn _wait_order<'py>(&self, py: Python<'py>, handle: u64, or_quote: bool, deadline: Option<f64>) -> PyResult<Bound<'py, PyAny>> {
        self.wait(py, deadline, |f| Condition::Order(handle, or_quote.then(|| f.quote_ready(None))))
    }
    #[pyo3(signature=(deadline, stream=None))]
    fn _wait_quote<'py>(&self, py: Python<'py>, deadline: Option<f64>, stream: Option<u64>) -> PyResult<Bound<'py, PyAny>> {
        self.wait(py, deadline, |f| Condition::Quote(f.quote_ready(stream)))
    }
    fn _wait_market<'py>(&self, py: Python<'py>, deadline: Option<f64>) -> PyResult<Bound<'py, PyAny>> {
        self.wait(py, deadline, |f| Condition::Market(f.market_ready()))
    }
    fn _wait_trade<'py>(&self, py: Python<'py>, deadline: Option<f64>) -> PyResult<Bound<'py, PyAny>> {
        self.wait(py, deadline, |_| Condition::Trade)
    }
    fn _submit<'py>(&self, py: Python<'py>, q: Request, quote: Py<PyPrice>, deadline: Option<f64>) -> PyResult<(u64, Bound<'py, PyAny>)> {
        self.request(py, Intent::Submit(q), deadline, Some(quote))
    }
    fn _replace<'py>(&self, py: Python<'py>, handle: u64, q: Request, quote: Py<PyPrice>, deadline: f64) -> PyResult<(u64, Bound<'py, PyAny>)> {
        self.request(py, Intent::Replace(handle, q), Some(deadline), Some(quote))
    }
    fn _cancel<'py>(&self, py: Python<'py>, handle: u64, deadline: f64) -> PyResult<Bound<'py, PyAny>> {
        Ok(self.request(py, Intent::Cancel(handle), Some(deadline), None)?.1)
    }
    fn _prepare_replace<'py>(&self, py: Python<'py>, handle: u64, deadline: f64) -> PyResult<Bound<'py, PyAny>> {
        Ok(self.request(py, Intent::PrepareReplace(handle), Some(deadline), None)?.1)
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
            .request_exercise(&r.key, self.id, request, deadline)?;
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
    if let Some(error) = quote_error(owner, symbol, quote.map(|q| q.bind(owner.py()).as_any()), purpose)? {
        return Err(unavailable(owner.py(), symbol, &error)?);
    }
    Ok(())
}

pub(super) fn quote_error(
    owner: &Bound<'_, PyAny>,
    symbol: &str,
    quote: Option<&Bound<'_, PyAny>>,
    purpose: &str,
) -> PyResult<Option<String>> {
    let py = owner.py();
    let kw = PyDict::new(py);
    kw.set_item("symbol", symbol)?;
    kw.set_item("purpose", purpose)?;
    py.import("axile.shared.market_data_validation")?
        .call_method("quote_error", (owner, quote), Some(&kw))?.extract()
}
