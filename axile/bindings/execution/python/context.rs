//! 算法通过执行腿提交意图，通过 runtime 访问同一账户。
use super::{
    algorithm::Callbacks,
    feed::{Feed, SharedFeed},
    price::PriceData,
    PyOrderState, PyProgress, PyTrade,
};
use axile_accounting::engine::{Condition, Intent, QuoteRequest, Watch};
use pyo3::{exceptions::PyRuntimeError, prelude::*};
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Clone, Copy)]
#[pyclass(
    frozen,
    get_all,
    skip_from_py_object,
    module = "axile.shared._native._trading"
)]
pub(in crate::bindings::execution) struct StockSession {
    pub phase: &'static str,
    pub trading_day: chrono::NaiveDate,
}

#[pyclass(frozen, subclass, weakref, module = "axile.shared._native._trading")]
pub(super) struct Leg {
    run: Py<Callbacks>,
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
    feed: SharedFeed,
    active: AtomicBool,
}

impl Leg {
    fn wait<'py>(
        &self,
        py: Python<'py>,
        deadline: Option<f64>,
        condition: impl FnOnce(&Feed) -> Condition,
    ) -> PyResult<Bound<'py, PyAny>> {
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
                .watch(
                    &mut book,
                    &run.key,
                    self.id,
                    condition(&feed),
                    deadline,
                    now,
                )
                .map_err(super::ledger::error)?
        };
        match watch {
            Watch::Ready(status, trade) => {
                let trade = trade.map(|row| PyTrade::from(*row));
                Ok((status, 0, trade).into_pyobject(py)?.into_any())
            }
            Watch::Pending(ticket) => Callbacks::suspend(self.run.bind(py), ticket, self.id),
        }
    }
    fn request<'py>(
        &self,
        py: Python<'py>,
        intent: Intent,
        deadline: Option<f64>,
        quote: Option<Py<PriceData>>,
    ) -> PyResult<(u64, Bound<'py, PyAny>)> {
        self.check()?;
        let ticket = self
            .feed
            .lock()
            .unwrap()
            .request(intent, deadline, quote.map(|p| p.get().0.clone()))
            .map_err(crate::bindings::error::to_py)?;
        Ok((
            ticket,
            Callbacks::suspend(self.run.bind(py), ticket, self.id)?,
        ))
    }

    fn check(&self) -> PyResult<()> {
        if !self.active.load(Ordering::Acquire) {
            return Err(PyRuntimeError::new_err("策略已退出"));
        }
        Ok(())
    }
    fn market_unavailable<T>(&self, py: Python<'_>, message: &str) -> PyResult<T> {
        Err(PyErr::from_value(
            py.import("axile.shared.market_data")?
                .call_method1("MarketDataUnavailableError", (&self.symbol, message))?,
        ))
    }

    fn require_market_trades(&self, py: Python<'_>) -> PyResult<()> {
        match py.detach(|| self.run.get().require_market_trades(&self.symbol)) {
            Ok(_) => Ok(()),
            Err(e) if e.interrupts_execution() => Err(crate::bindings::error::to_py(e)),
            Err(e) => self.market_unavailable(py, &e.message),
        }
    }

    pub fn close(&self) {
        self.active.store(false, Ordering::Release);
        self.feed.lock().unwrap().close();
    }
}

#[pymethods]
impl Leg {
    #[getter]
    fn runtime(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        crate::bindings::api::strategy_view(
            self.run
                .get()
                .broker
                .account()
                .map_err(crate::bindings::error::to_py)?
                .as_ref(),
            py,
        )
    }
    /// 同轮重规划沿用首次读取的规则。未单独配置的标的共用默认值。
    #[getter]
    fn rules<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let run = self.run.get();
        let views = run
            .1
            .rule_views
            .get_or_init(py, || pyo3::types::PyDict::new(py).unbind())
            .bind(py);
        let configured = run.inputs.trade_rules.get(&self.symbol);
        let key = configured.map(|_| self.symbol.as_str());
        if let Some(view) = views.get_item(key)? {
            return Ok(view);
        }
        let rule = super::pricing::rules(configured, run.inputs.quantity);
        let view = run
            .1
            .factory
            .bind(py)
            .call_method1("readonly", (axile_storage::python::json_to_py(py, &rule)?,))?;
        views.set_item(key, &view)?;
        Ok(view)
    }
    /// 股票调仓开始时的交易阶段和交易日，同轮执行共享。
    #[getter]
    fn stock_session(&self) -> Option<StockSession> {
        self.run
            .get()
            .inputs
            .stock_session
            .map(|(phase, trading_day)| StockSession { phase, trading_day })
    }
    #[new]
    fn new(py: Python<'_>, run: Py<Callbacks>) -> PyResult<Self> {
        let cmd = &run.get().0;
        let id = cmd.command.leg;
        let symbol = cmd.command.symbol.clone();
        let plans = run.get().1.plans.lock().unwrap();
        let (algorithm, memory) = &plans[&symbol];
        Ok(Self {
            run: run.clone_ref(py),
            function: algorithm.function.clone_ref(py),
            id,
            symbol,
            feed: cmd.feed.clone(),
            active: true.into(),
            params: algorithm.params.clone_ref(py),
            memory: memory.clone_ref(py).into_any(),
            tick_size: cmd.tick_size(),
        })
    }
    #[getter]
    fn _trace_leg(&self) -> u64 {
        self.id
    }

    fn _invoke<'py>(slf: &Bound<'py, Self>) -> PyResult<Bound<'py, PyAny>> {
        let leg = slf.get();
        let py = slf.py();
        let run = leg.run.get();
        run.1
            .legs
            .lock()
            .unwrap()
            .insert(leg.id, slf.clone().unbind());
        leg.function.bind(py).call1((slf,))
    }

    fn _market_trades(&self, py: Python<'_>) -> PyResult<()> {
        self.check()?;
        // 插件在确认订阅之前就可能推送首笔成交。
        if !self.feed.lock().unwrap().open_market() {
            return Ok(());
        }
        self.require_market_trades(py)
            .inspect_err(|_| self.feed.lock().unwrap().close_market())
    }

    fn _latest(&self, py: Python<'_>) -> PyResult<Option<PriceData>> {
        self.check()?;
        let account = self
            .run
            .get()
            .broker
            .account()
            .map_err(crate::bindings::error::to_py)?;
        if account.plugin.manifest["signal"] == true {
            py.detach(|| self.run.get().refresh_signal_quote(&self.symbol))
                .map_err(crate::bindings::error::to_py)?;
            self.check()?;
        }
        let data = self.feed.lock().unwrap().latest();
        let checks = super::price::validation::Validation::new(&account);
        if let Some(error) = checks.error(&self.symbol, data.as_ref(), "sizing") {
            return self.market_unavailable(py, error);
        }
        Ok(data.map(PriceData::from))
    }
    #[getter]
    fn market_volume(&self, py: Python<'_>) -> PyResult<f64> {
        self.check()?;
        loop {
            let observation = self.feed.lock().unwrap().volume();
            match observation {
                Ok(Some(total)) => return Ok(total),
                Ok(None) => self
                    .require_market_trades(py)
                    .inspect_err(|_| self.feed.lock().unwrap().abort_volume())?,
                Err(message) => return self.market_unavailable(py, message),
            }
        }
    }
    #[getter]
    fn now(&self) -> f64 {
        self.run.get().0.now()
    }
    fn progress(&self) -> PyResult<PyProgress> {
        self.run
            .get()
            .0
            .position()
            .map(|row| PyProgress { row })
            .map_err(super::ledger::error)
    }
    fn _orders(&self) -> PyResult<Vec<u64>> {
        let r = self.run.get();
        r.strategy_orders(&r.key, self.id)
    }
    fn _order(&self, handle: u64) -> PyResult<PyOrderState> {
        let r = self.run.get();
        r.strategy_order(&r.key, self.id, handle)
    }
    fn _trades(&self, handle: Option<u64>) -> PyResult<Vec<PyTrade>> {
        let r = self.run.get();
        r.strategy_trades(&r.key, self.id, handle)
    }
    fn _open_stream(&self) -> PyResult<u64> {
        self.check()?;
        Ok(self.feed.lock().unwrap().open_stream())
    }
    fn _close_stream(&self, id: u64) {
        self.feed.lock().unwrap().close_stream(id)
    }
    fn _pop_quote(&self, id: u64) -> Option<PriceData> {
        self.feed.lock().unwrap().pop_quote(id).map(PriceData::from)
    }
    fn _pop_trade(&self, py: Python<'_>) -> PyResult<Option<Py<PyAny>>> {
        let trade = self.feed.lock().unwrap().pop_trade();
        trade
            .map(|t| {
                Ok(py
                    .import("axile.algorithms.core.context")?
                    .getattr("MarketTrade")?
                    .call1(t)?
                    .unbind())
            })
            .transpose()
    }
    fn _wait_until<'py>(&self, py: Python<'py>, deadline: f64) -> PyResult<Bound<'py, PyAny>> {
        self.wait(py, Some(deadline), |_| Condition::Until)
    }
    fn _wait_order<'py>(
        &self,
        py: Python<'py>,
        handle: u64,
        or_quote: bool,
        deadline: Option<f64>,
    ) -> PyResult<Bound<'py, PyAny>> {
        self.wait(py, deadline, |f| {
            Condition::Order(handle, or_quote.then(|| f.quote_ready(None)))
        })
    }
    #[pyo3(signature=(deadline, stream=None))]
    fn _wait_quote<'py>(
        &self,
        py: Python<'py>,
        deadline: Option<f64>,
        stream: Option<u64>,
    ) -> PyResult<Bound<'py, PyAny>> {
        self.wait(py, deadline, |f| Condition::Quote(f.quote_ready(stream)))
    }
    fn _wait_market<'py>(
        &self,
        py: Python<'py>,
        deadline: Option<f64>,
    ) -> PyResult<Bound<'py, PyAny>> {
        self.wait(py, deadline, |f| Condition::Market(f.market_ready()))
    }
    fn _wait_trade<'py>(
        &self,
        py: Python<'py>,
        deadline: Option<f64>,
    ) -> PyResult<Bound<'py, PyAny>> {
        self.wait(py, deadline, |_| Condition::Trade)
    }
    fn _protected<'py>(
        &self,
        py: Python<'py>,
        q: QuoteRequest,
        quote: Py<PriceData>,
        deadline: Option<f64>,
        plan: &str,
    ) -> PyResult<(u64, Bound<'py, PyAny>)> {
        self.check()?;
        let plan = serde_json::from_str(plan)
            .map_err(|e| pyo3::exceptions::PyValueError::new_err(format!("条件单参数无效：{e}")))?;
        let ticket = self
            .feed
            .lock()
            .unwrap()
            .protected(q, deadline, quote.get().0.clone(), plan)
            .map_err(crate::bindings::error::to_py)?;
        Ok((
            ticket,
            Callbacks::suspend(self.run.bind(py), ticket, self.id)?,
        ))
    }
    fn _protect_position(
        &self,
        py: Python<'_>,
        plan: &str,
        long: bool,
        quantity: f64,
        average: f64,
    ) -> PyResult<()> {
        self.check()?;
        let tick = self
            .tick_size
            .ok_or_else(|| PyRuntimeError::new_err("缺少保护价格最小单位"))?;
        let plan = serde_json::from_str(plan)
            .map_err(|e| pyo3::exceptions::PyValueError::new_err(format!("条件单参数无效：{e}")))?;
        let run = self.run.get();
        py.detach(|| {
            run.broker.account()?.protect_position(
                &run.key,
                &self.symbol,
                long,
                quantity,
                average,
                tick,
                plan,
            )
        })
        .map_err(crate::bindings::error::to_py)
    }
    fn _cancel_protection(&self, py: Python<'_>, id: &str) -> PyResult<()> {
        self.check()?;
        let run = self.run.get();
        py.detach(|| run.broker.account()?.cancel_protection(&run.key, id))
            .map_err(crate::bindings::error::to_py)
    }
    fn _conditional_detail(&self, py: Python<'_>, id: &str) -> PyResult<Option<String>> {
        self.check()?;
        py.detach(|| self.run.get().broker.account()?.conditional_detail(id))
            .map(|v| v.map(|x| x.to_string()))
            .map_err(crate::bindings::error::to_py)
    }
    fn _submit<'py>(
        &self,
        py: Python<'py>,
        q: QuoteRequest,
        quote: Py<PriceData>,
        deadline: Option<f64>,
    ) -> PyResult<(u64, Bound<'py, PyAny>)> {
        self.request(py, Intent::Submit(q), deadline, Some(quote))
    }
    fn _replace<'py>(
        &self,
        py: Python<'py>,
        handle: u64,
        q: QuoteRequest,
        quote: Py<PriceData>,
        deadline: f64,
    ) -> PyResult<(u64, Bound<'py, PyAny>)> {
        self.request(py, Intent::Replace(handle, q), Some(deadline), Some(quote))
    }
    fn _cancel<'py>(
        &self,
        py: Python<'py>,
        handle: u64,
        deadline: f64,
    ) -> PyResult<Bound<'py, PyAny>> {
        Ok(self
            .request(py, Intent::Cancel(handle), Some(deadline), None)?
            .1)
    }
    fn _prepare_replace<'py>(
        &self,
        py: Python<'py>,
        handle: u64,
        deadline: f64,
    ) -> PyResult<Bound<'py, PyAny>> {
        Ok(self
            .request(py, Intent::PrepareReplace(handle), Some(deadline), None)?
            .1)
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
        let ticket = r.request_exercise(&r.key, self.id, request, deadline)?;
        Callbacks::suspend(self.run.bind(py), ticket, self.id)
    }
}
