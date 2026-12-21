//! 盘口与来源时间属于同一次观测。交易接口更正时间、补齐字段时保留原快照。
use super::facts::snapshot;
use pyo3::{exceptions::PyValueError, prelude::*, types::PyDict};
use std::sync::Arc;

type Levels = Vec<(f64, f64)>;

fn valid_side(side: &Levels, descending: bool) -> bool {
    side.first().is_some_and(|(_, q)| *q > 0.)
        && side
            .iter()
            .all(|(p, q)| p.is_finite() && q.is_finite() && *p > 0. && *q >= 0.)
        && side.windows(2).all(|pair| {
            if descending {
                pair[0].0 > pair[1].0
            } else {
                pair[0].0 < pair[1].0
            }
        })
}

fn valid(bids: &Levels, asks: &Levels) -> bool {
    valid_side(bids, true) && valid_side(asks, false) && bids[0].0 <= asks[0].0
}

// 信号跟随使用的标记价与可选资金费。行情不保留任何 SDK 对象。
type MarkEvent = (i64, f64, Option<f64>);

#[derive(Clone, PartialEq)]
#[pyclass(
    frozen,
    skip_from_py_object,
    name = "PriceData",
    module = "axile.shared._native._trading"
)]
pub(super) struct PyPrice {
    row: Arc<(String, f64, Levels, Levels, f64, f64)>,
    #[pyo3(get)]
    pub(super) timestamp: i64,
    #[pyo3(get)]
    update_time: String,
    #[pyo3(get)]
    volume_known: bool,
    #[pyo3(get)]
    volume_is_cumulative: bool,
    #[pyo3(get)]
    source: String,
    #[pyo3(get)]
    time_basis: String,
    #[pyo3(get)]
    native_symbol: String,
    #[pyo3(get)]
    exchange_id: String,
    #[pyo3(get)]
    trading_day: String,
    #[pyo3(get)]
    received_at: f64,
    #[pyo3(get)]
    lower_limit_price: f64,
    #[pyo3(get)]
    upper_limit_price: f64,
    #[pyo3(get)]
    pre_settlement_price: Option<f64>,
    #[pyo3(get)]
    volume_multiple: Option<f64>,
    #[pyo3(get)]
    price_tick: Option<f64>,
    #[pyo3(get)]
    valuation_reference: bool,
    #[pyo3(get)]
    valuation_source: Option<String>,
    #[pyo3(get)]
    event_date: String,
    #[pyo3(get)]
    event_clock: String,
    #[pyo3(get)]
    event_millisec: i64,
    #[pyo3(get)]
    event_time_source: String,
    #[pyo3(get)]
    event_time_status: String,
    #[pyo3(get)]
    event_time_reason: String,
    #[pyo3(get)]
    raw_trading_day: String,
    #[pyo3(get)]
    normalized_date: String,
    #[pyo3(get)]
    price_basis: String,
    #[pyo3(get)]
    last_trade_price: Option<f64>,
    #[pyo3(get)]
    mark_price: Option<f64>,
    #[pyo3(get)]
    quote_to_base_rate: Option<f64>,
    #[pyo3(get)]
    follow_events: Option<Vec<MarkEvent>>,
    #[pyo3(get)]
    sim_time_us: Option<i64>,
    #[pyo3(get)]
    sim_seq: Option<i64>,
    #[pyo3(get)]
    valid_until_us: Option<i64>,
    #[pyo3(get)]
    field_quality: Option<std::collections::HashMap<String, String>>,
    #[pyo3(get)]
    error: Option<String>,
}

snapshot! { PyPrice {
    symbol: str = (0),
    last_price: f64 = (1),
    bids: Levels = (2),
    asks: Levels = (3),
    volume: f64 = (4),
    turnover: f64 = (5),
} [timestamp, update_time, volume_known, volume_is_cumulative, source,
    time_basis, native_symbol, exchange_id, trading_day, received_at,
    lower_limit_price, upper_limit_price, pre_settlement_price, volume_multiple, price_tick,
    valuation_reference, valuation_source, event_date, event_clock, event_millisec,
    event_time_source, event_time_status, event_time_reason, raw_trading_day, normalized_date,
    price_basis, last_trade_price, mark_price, quote_to_base_rate, follow_events,
    sim_time_us, sim_seq, valid_until_us, field_quality, error] |_price, _py| {}
    #[new]
    #[allow(clippy::too_many_arguments)]
    #[pyo3(signature=(*, symbol, last_price, bids, asks, volume, timestamp, update_time, turnover=0.,
        volume_known=true, volume_is_cumulative=false, source="", time_basis="",
        native_symbol="", exchange_id="", trading_day="", received_at=0.,
        lower_limit_price=0., upper_limit_price=0., pre_settlement_price=None, volume_multiple=None,
        price_tick=None, valuation_reference=false, valuation_source=None, event_date="",
        event_clock="", event_millisec=0, event_time_source="", event_time_status="",
        event_time_reason="", raw_trading_day="", normalized_date="", price_basis="",
        last_trade_price=None, mark_price=None, quote_to_base_rate=None, follow_events=None,
        sim_time_us=None, sim_seq=None, valid_until_us=None, field_quality=None,
        error=None))]
    fn new(
        symbol: String,
        last_price: f64,
        bids: Levels,
        asks: Levels,
        volume: f64,
        timestamp: i64,
        update_time: String,
        turnover: f64,
        volume_known: bool,
        volume_is_cumulative: bool,
        source: &str,
        time_basis: &str,
        native_symbol: &str,
        exchange_id: &str,
        trading_day: &str,
        received_at: f64,
        lower_limit_price: f64,
        upper_limit_price: f64,
        pre_settlement_price: Option<f64>,
        volume_multiple: Option<f64>,
        price_tick: Option<f64>,
        valuation_reference: bool,
        valuation_source: Option<String>,
        event_date: &str,
        event_clock: &str,
        event_millisec: i64,
        event_time_source: &str,
        event_time_status: &str,
        event_time_reason: &str,
        raw_trading_day: &str,
        normalized_date: &str,
        price_basis: &str,
        last_trade_price: Option<f64>,
        mark_price: Option<f64>,
        quote_to_base_rate: Option<f64>,
        follow_events: Option<Vec<MarkEvent>>,
        sim_time_us: Option<i64>,
        sim_seq: Option<i64>,
        valid_until_us: Option<i64>,
        field_quality: Option<std::collections::HashMap<String, String>>,
        error: Option<String>,
    ) -> Self {
        Self {
            row: Arc::new((symbol, last_price, bids, asks, volume, turnover)),
            timestamp,
            update_time,
            volume_known,
            volume_is_cumulative,
            source: source.into(),
            time_basis: time_basis.into(),
            native_symbol: native_symbol.into(),
            exchange_id: exchange_id.into(),
            trading_day: trading_day.into(),
            received_at,
            lower_limit_price,
            upper_limit_price,
            pre_settlement_price,
            volume_multiple,
            price_tick,
            valuation_reference,
            valuation_source,
            event_date: event_date.into(),
            event_clock: event_clock.into(),
            event_millisec,
            event_time_source: event_time_source.into(),
            event_time_status: event_time_status.into(),
            event_time_reason: event_time_reason.into(),
            raw_trading_day: raw_trading_day.into(),
            normalized_date: normalized_date.into(),
            price_basis: price_basis.into(),
            last_trade_price,
            mark_price,
            quote_to_base_rate,
            follow_events,
            sim_time_us,
            sim_seq,
            valid_until_us,
            field_quality,
            error,
        }
    }

    #[allow(clippy::too_many_arguments)]
    #[pyo3(signature=(*,
        timestamp=None, update_time=None, volume_known=None, source=None,
        time_basis=None, exchange_id=None, trading_day=None, received_at=None,
        lower_limit_price=None, upper_limit_price=None, pre_settlement_price=None, volume_multiple=None,
        price_tick=None, valuation_reference=None, valuation_source=None, event_time_status=None,
        event_time_reason=None, raw_trading_day=None, normalized_date=None))]
    fn updated(
        &self,
        timestamp: Option<i64>,
        update_time: Option<String>,
        volume_known: Option<bool>,
        source: Option<String>,
        time_basis: Option<String>,
        exchange_id: Option<String>,
        trading_day: Option<String>,
        received_at: Option<f64>,
        lower_limit_price: Option<f64>,
        upper_limit_price: Option<f64>,
        pre_settlement_price: Option<f64>,
        volume_multiple: Option<f64>,
        price_tick: Option<f64>,
        valuation_reference: Option<bool>,
        valuation_source: Option<String>,
        event_time_status: Option<String>,
        event_time_reason: Option<String>,
        raw_trading_day: Option<String>,
        normalized_date: Option<String>,
    ) -> Self {
        Self {
            timestamp: timestamp.unwrap_or(self.timestamp),
            update_time: update_time.unwrap_or_else(|| self.update_time.clone()),
            volume_known: volume_known.unwrap_or(self.volume_known),
            source: source.unwrap_or_else(|| self.source.clone()),
            time_basis: time_basis.unwrap_or_else(|| self.time_basis.clone()),
            exchange_id: exchange_id.unwrap_or_else(|| self.exchange_id.clone()),
            trading_day: trading_day.unwrap_or_else(|| self.trading_day.clone()),
            received_at: received_at.unwrap_or(self.received_at),
            lower_limit_price: lower_limit_price.unwrap_or(self.lower_limit_price),
            upper_limit_price: upper_limit_price.unwrap_or(self.upper_limit_price),
            pre_settlement_price: pre_settlement_price.or(self.pre_settlement_price),
            volume_multiple: volume_multiple.or(self.volume_multiple),
            price_tick: price_tick.or(self.price_tick),
            valuation_reference: valuation_reference.unwrap_or(self.valuation_reference),
            valuation_source: valuation_source.or_else(|| self.valuation_source.clone()),
            event_time_status: event_time_status.unwrap_or_else(|| self.event_time_status.clone()),
            event_time_reason: event_time_reason.unwrap_or_else(|| self.event_time_reason.clone()),
            raw_trading_day: raw_trading_day.unwrap_or_else(|| self.raw_trading_day.clone()),
            normalized_date: normalized_date.unwrap_or_else(|| self.normalized_date.clone()),
            ..self.clone()
        }
    }

    #[getter]
    fn known_volume(&self) -> Option<f64> {
        self.volume_known.then_some(self.row.4)
    }
    #[staticmethod]
    fn valid_book(bids: Levels, asks: Levels) -> bool {
        valid(&bids, &asks)
    }
    #[getter]
    pub(super) fn reference_price(&self)->f64 {
        if self.timestamp>0 && self.row.1.is_finite() && self.row.1>0. {self.row.1} else {0.}
    }
    #[getter]
    pub(super) fn book_valid(&self) -> bool {
        valid(&self.row.2, &self.row.3)
    }
    fn get_spread(&self) -> Option<f64> {
        Some(self.row.3.first()?.0 - self.row.2.first()?.0)
    }
    fn get_mid_price(&self) -> Option<f64> {
        Some(self.row.2.first()?.0 / 2. + self.row.3.first()?.0 / 2.)
    }
    fn is_valid(&self) -> bool {
        self.book_valid() && self.reference_price()>0.
    }
    #[getter]
    fn timestamp_datetime<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, pyo3::types::PyDateTime>> {
        pyo3::types::PyDateTime::from_timestamp(py, self.timestamp as f64 / 1000., None)
    }
    fn to_dict<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> { self._snapshot(py) }
    fn validate(&self) -> PyResult<()> {
        if self
            .row
            .2
            .iter()
            .chain(&self.row.3)
            .any(|(p, q)| !p.is_finite() || !q.is_finite())
        {
            return Err(PyValueError::new_err("盘口价格和数量必须是有限数值"));
        }
        Ok(())
    }
    fn __eq__(&self, other: &Self) -> bool {
        self == other
    }
    fn __repr__(&self) -> String {
        format!(
            "PriceData(symbol={}, last_price={}, timestamp={})",
            self.row.0, self.row.1, self.timestamp
        )
    }
}

use super::{
    engine::{condition, intent, Request},
    executor::PyExecutor,
    ledger::error,
};
use std::collections::{HashMap, VecDeque};

// 每条执行腿独占订阅。仅逐帧消费者需要队列，盘口和决策证据共享不可变快照。
#[pyclass(name = "MarketFeed", module = "axile.shared._native._trading")]
pub(super) struct PyFeed {
    run: String,
    leg: u64,
    symbol: String,
    latest: Option<Py<PyPrice>>,
    unread: bool,
    incremental: bool,
    serial: u64,
    streams: HashMap<u64, VecDeque<Py<PyPrice>>>,
    market: Option<VecDeque<Py<PyAny>>>,
    decisions: HashMap<u64, Py<PyPrice>>,
}

#[pymethods]
impl PyFeed {
    #[new]
    pub(super) fn new(run: String, leg: u64, symbol: String, latest: Option<Py<PyPrice>>) -> Self {
        Self {
            run,
            leg,
            symbol,
            latest,
            unread: false,
            incremental: false,
            serial: 0,
            streams: HashMap::new(),
            market: None,
            decisions: HashMap::new(),
        }
    }
    pub(super) fn quote(&mut self, py: Python<'_>, engine: &mut PyExecutor, quote: Py<PyPrice>) -> bool {
        let data = quote.get();
        if data.row.0 != self.symbol {
            return false;
        }
        let volume = if self.incremental {
            data.known_volume()
        } else {
            Some(0.)
        };
        let mut notify = !self.unread || self.incremental;
        for queue in self.streams.values_mut() {
            notify |= queue.is_empty();
            queue.push_back(quote.clone_ref(py));
        }
        self.latest = Some(quote);
        self.unread = true;
        notify && engine.0.market_event(&self.run, self.leg, false, volume)
    }
    pub(super) fn trade(&mut self, engine: &mut PyExecutor, trade: Py<PyAny>) -> bool {
        let Some(queue) = self.market.as_mut() else {
            return false;
        };
        queue.push_back(trade);
        queue.len() == 1 && engine.0.market_event(&self.run, self.leg, true, Some(0.))
    }
    pub(super) fn latest(&mut self, py: Python<'_>) -> Option<Py<PyPrice>> {
        self.unread = false;
        self.latest.as_ref().map(|q| q.clone_ref(py))
    }
    fn refresh(&mut self, quote: Option<Py<PyPrice>>) {
        self.latest = quote;
    }
    pub(super) fn open_stream(&mut self) -> u64 {
        self.serial += 1;
        self.streams.insert(self.serial, VecDeque::new());
        self.serial
    }
    pub(super) fn close_stream(&mut self, id: u64) {
        self.streams.remove(&id);
    }
    pub(super) fn pop_quote(&mut self, id: u64) -> Option<Py<PyPrice>> {
        self.streams.get_mut(&id)?.pop_front()
    }
    pub(super) fn open_market(&mut self) -> bool {
        if self.market.is_some() {
            return false;
        }
        self.market = Some(VecDeque::new());
        true
    }
    pub(super) fn close_market(&mut self) -> bool {
        self.market.take().is_some()
    }
    pub(super) fn close(&mut self) -> bool {
        self.streams.clear();
        self.close_market()
    }
    pub(super) fn pop_trade(&mut self) -> Option<Py<PyAny>> {
        self.market.as_mut()?.pop_front()
    }

    // 到达和等待登记均在同一借用内完成，避免在空队列检查后漏掉唤醒。
    pub(super) fn watch(
        &self,
        py: Python<'_>,
        engine: &mut PyExecutor,
        kind: &str,
        index: u64,
        deadline: Option<f64>,
        stream: Option<u64>,
    ) -> PyResult<u64> {
        let ready = match stream {
            Some(id) => self.streams.get(&id).is_some_and(|q| !q.is_empty()),
            None if kind == "market" => self.market.as_ref().is_some_and(|q| !q.is_empty()),
            None => self.unread,
        };
        engine
            .0
            .watch(
                &mut engine.1.try_borrow_mut(py)?.0,
                &self.run,
                self.leg,
                condition(kind, index, ready)?,
                deadline,
            )
            .map_err(error)
    }
    pub(super) fn volume(&mut self, engine: &mut PyExecutor) -> PyResult<(Option<f64>, bool)> {
        let q = self
            .latest
            .as_ref()
            .ok_or_else(|| PyValueError::new_err("无市场量观测起点"))?
            .get();
        let (value, at) = if q.volume_is_cumulative {
            (q.known_volume(), Some(q.timestamp))
        } else {
            (Some(0.), None)
        };
        let total = engine
            .0
            .strategy_volume(&self.run, self.leg, value, at)
            .map_err(error)?;
        self.incremental = at.is_none();
        Ok((total, self.incremental))
    }
    pub(super) fn request(
        &mut self,
        py: Python<'_>,
        engine: &mut PyExecutor,
        kind: &str,
        handle: u64,
        q: Request,
        deadline: Option<f64>,
        quote: Option<Py<PyPrice>>,
    ) -> PyResult<u64> {
        let ticket = engine
            .0
            .request(
                &mut engine.1.try_borrow_mut(py)?.0,
                &self.run,
                self.leg,
                intent(kind, handle, q)?,
                deadline,
            )
            .map_err(error)?;
        if let Some(data) = quote {
            self.decisions.insert(ticket, data);
        }
        Ok(ticket)
    }
    pub(super) fn decision(&self, py: Python<'_>, ticket: u64) -> Option<Py<PyPrice>> {
        self.decisions.get(&ticket).map(|q| q.clone_ref(py))
    }
    pub(super) fn forget(&mut self, ticket: u64) {
        self.decisions.remove(&ticket);
    }
}
