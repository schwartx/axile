//! 算法通过执行腿提交意图，通过 runtime 访问同一账户。
use super::{
    dispatcher::CallbackDispatcher,
    driver::Run,
    engine::{PyCommand, PyOrderState, PyProgress},
    facts::PyQuantities,
    feed::Feed,
    price::PyPrice,
    PyTrade,
};
use axile_accounting::engine::{Condition, Intent, Watch};
use pyo3::{
    exceptions::{PyNotImplementedError, PyRuntimeError, PyValueError},
    prelude::*,
};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Mutex,
};

#[pyclass(frozen, get_all, module = "axile.shared._native._trading")]
pub(super) struct StockSession {
    pub phase: &'static str,
    pub trading_day: chrono::NaiveDate,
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
    tick_size: Option<f64>,
    dispatcher: Py<CallbackDispatcher>,
    feed: Mutex<Feed>,
    active: AtomicBool,
}
type Request = (Option<f64>, f64, bool, bool);

impl Leg {
    fn wait<'py>(&self, py: Python<'py>, deadline: Option<f64>, condition: impl FnOnce(&Feed) -> Condition) -> PyResult<Bound<'py, PyAny>> {
        self.check()?;
        let run = self.run.get();
        // 读取未消费行情、检查条件和登记等待共用锁，避免在检查与登记之间漏掉回报。
        let watch = {
            let feed = self.feed.lock().unwrap();
            let mut driver = run.engine.driver();
            let mut book = run.engine.ledger.lock();
            let now = run
                .control
                .stop_requested(book.interruption())
                .is_none()
                .then(|| run.control.clock.monotonic());
            driver
                .watch(&mut book, &run.key, self.id, condition(&feed), deadline, now)
                .map_err(super::ledger::error)?
        };
        match watch {
            Watch::Ready(status, trade) => {
                let trade = trade.map(|row| PyTrade::from(*row));
                Ok((status, 0, trade).into_pyobject(py)?.into_any())
            }
            Watch::Pending(ticket) => Run::suspend(self.run.bind(py), ticket, self.id),
        }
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
    /// 同轮重规划沿用首次读取的规则。未单独配置的标的共用默认值。
    #[getter]
    fn rules<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let run = self.run.get();
        let views = run.rule_views.bind(py);
        let configured = run.inputs.trade_rules.get(&self.symbol);
        let key = configured.map(|_| self.symbol.as_str());
        if let Some(view) = views.get_item(key)? {
            return Ok(view);
        }
        let rule = super::pricing::rules(configured, run.inputs.quantity);
        let view = py.import("axile.algorithms.core.base")?.call_method1(
            "_readonly",
            (axile_storage::python::json_to_py(py, &rule)?,),
        )?;
        views.set_item(key, &view)?;
        Ok(view)
    }
    /// 股票调仓开始时的交易阶段和交易日，同轮执行共享。
    #[getter]
    fn stock_session(&self) -> Option<&Py<StockSession>> {
        self.run.get().inputs.stock_session.as_ref()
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
    fn _setup(&self) -> PyResult<(f64, f64, f64, bool, bool, bool)> {
        Ok(self.progress()?.row.1)
    }
    fn _position(&self) -> PyResult<Option<PyQuantities>> {
        Ok(self.progress()?.row.0.map(|row| PyQuantities { row }))
    }
    /// 本腿已核对的有效成交数量。
    #[getter]
    fn filled(&self) -> PyResult<f64> {
        Ok(self.progress()?.row.2.0)
    }
    /// 尚未释放的委托数量。
    #[getter]
    fn pending(&self) -> PyResult<f64> {
        Ok(self.progress()?.row.2.1)
    }
    /// 尚需成交的数量，含在途部分。
    #[getter]
    fn remaining(&self) -> PyResult<f64> {
        Ok(self.progress()?.row.2.2)
    }
    /// 扣除在途量、冻结和数量步长约束后的可发量。
    #[getter]
    fn available(&self) -> PyResult<f64> {
        Ok(self.progress()?.row.2.3)
    }
    /// 当前执行腿已核清且达到目标。
    #[getter]
    fn finished(&self) -> PyResult<bool> {
        Ok(self.progress()?.row.2.4)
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
    let account = crate::runtime::api::account(owner)?;
    let checks = super::price::validation::Validation::new(&account, &owner.getattr("broker")?)?;
    if let Some(error) = checks.error(symbol, quote.map(Py::get), purpose) {
        return Err(unavailable(owner.py(), symbol, error)?);
    }
    Ok(())
}
