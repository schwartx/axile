//! Python 仅负责参数提取与错误类型映射。
use super::engine::PyQuantities;
use super::{
    assets::{PyAssets, PyPosition},
    facts::{PyOrder, PyTrade},
};
use axile_accounting::brokers::{BalanceUpdate, WalletDetail, WalletFunds, WalletSnapshot};
use axile_accounting::engine;
use axile_accounting::session::OrderMetadata;
use axile_accounting::valuation;
use axile_accounting::{
    activity::{Failure, Query},
    assets,
    resident::*,
    WalletRow,
};
use pyo3::{
    exceptions::{PyRuntimeError, PyValueError},
    prelude::*,
};
use std::collections::{HashMap, HashSet};

type PyOrderMetadata = (
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    (String, pyo3::Py<pyo3::types::PyDict>),
);

fn order_metadata(py: Python<'_>, row: &OrderMetadata) -> PyResult<PyOrderMetadata> {
    Ok((
        row.execution_id.clone(),
        row.intent_id.clone(),
        row.parent_order_id.clone(),
        row.position_side.clone(),
        (row.context.0.clone(),axile_storage::python::json_to_py(py,&serde_json::from_str(&row.context.1).unwrap())?.into_bound(py).cast_into::<pyo3::types::PyDict>()?.unbind()),
    ))
}
pub(super) fn views<T, V: From<T>>(rows: Vec<T>) -> Vec<V> {
    rows.into_iter().map(V::from).collect()
}

pub(super) fn error(e: Error) -> PyErr {
    match e {
        Error::Invalid(s) => PyValueError::new_err(s),
        Error::Runtime(s) => PyRuntimeError::new_err(s),
    }
}

// PyErr 延迟到归还账本借用后再构造 Python 异常。不能在这里触发可能释放 GIL 的异常归一化。
pyo3::create_exception!(_trading, CommandError, PyRuntimeError);

fn command_error(e: Error) -> PyErr {
    let f = engine::Failure::from(e);
    CommandError::new_err((f.message, f.code, f.retry_after))
}

#[pyclass(
    subclass,
    name = "AccountLedger",
    module = "axile.shared._native._trading"
)]
pub(crate) struct PyLedger(
    pub(crate) crate::runtime::ledger::Ledger,
    pub(super) Option<super::replay::Binding>,
    pub(super) HashSet<Key>,
);

#[derive(FromPyObject)]
enum FillTerms {
    #[pyo3(transparent)]
    Instrument((Option<f64>, bool, bool)),
    #[pyo3(transparent)]
    Wallet(String),
}

#[derive(FromPyObject, IntoPyObject)]
enum ClientReport {
    #[pyo3(transparent)]
    Order(Py<PyOrder>),
    #[pyo3(transparent)]
    Trade(Py<PyTrade>),
}

type Cursor = ((u64, u64, bool), super::replay::Cursor);
type Effects = Option<bool>;
type Confirmation = (bool, Option<PyOrder>, bool, Effects);

impl PyLedger {
    fn identify_stock(&mut self, py: Python<'_>, mut fact: ClientReport) -> PyResult<ClientReport> {
        let (symbol, id, client, exchange) = match &fact {
            ClientReport::Order(o) => {
                let (key, _, info, _) = &o.get().row;
                (
                    &key.0,
                    &key.1,
                    &info.client_order_id,
                    &info.exchange_order_id,
                )
            }
            ClientReport::Trade(t) => {
                let (key, fill, info, _) = &t.get().row;
                (
                    &key.0,
                    &fill.0,
                    &info.client_order_id,
                    &info.exchange_order_id,
                )
            }
        };
        let canonical = if client.is_empty() && exchange.is_empty() {
            id.clone()
        } else {
            self.0.lock()
                .client_order_id(symbol.clone(), client.clone(), exchange.clone())
                .map_err(error)?
        };
        let changed = canonical != *id;
        match &mut fact {
            ClientReport::Order(order) => {
                if changed {
                    let mut row = order.get().row.clone();
                    row.0 .1 = canonical;
                    let execution_id = order.get().execution_id.clone();
                    *order = Py::new(py, PyOrder { row, execution_id })?;
                }
            }
            ClientReport::Trade(trade) => {
                if changed {
                    let mut row = trade.get().row.clone();
                    row.1 .0 = canonical;
                    *trade = Py::new(py, PyTrade::from(row))?;
                }
            }
        }
        Ok(fact)
    }
    // 回放只需检查本次调用前尚未归属的键，不保留第二份成交。
    fn cursor(&self) -> Cursor {
        let book=self.0.lock();
        (
            book.change_cursor(),
            self.1
                .as_ref()
                .map(|replay| replay.cursor(&book))
                .unwrap_or_default(),
        )
    }

    pub(crate) fn publish_trades(&mut self) -> PyResult<()> {
        Ok(self.0.publish_trades()?)
    }

    fn effects(&mut self, py: Python<'_>, before: Cursor) -> PyResult<Effects> {
        self.publish_trades()?;
        if let Some(replay) = &self.1 {
            replay.capture_resolved(&self.0.lock(), py, before.1);
        }
        Ok(self.0.lock().changed_since(before.0))
    }
}

#[pymethods]
impl PyLedger {
    #[new]
    #[pyo3(signature = (started=None))]
    fn new(started: Option<String>) -> Self {
        Self(crate::runtime::ledger::Ledger::new(started), None, HashSet::new())
    }

    #[pyo3(signature=(capture=None))]
    pub(super) fn bind_replay(&mut self, py: Python<'_>, capture: Option<Py<super::replay::Capture>>) {
        self.1 = capture.map(|handle| super::replay::Binding::new(py, handle, &self.0.lock()));
    }
    fn missing_orders(&self) -> Vec<Key> {
        self.0.lock().missing_orders().into_iter().map(|(s,k)|(s.to_owned(),k.to_owned())).collect()
    }
    fn needs_fills(&self, totals: &PyTurnover) -> bool {
        self.0.lock().needs_fills(&totals.0)
    }
    pub(crate) fn trading_day(&mut self, day: String) -> PyResult<bool> {
        self.publish_trades()?;
        Ok(self.0.lock().trading_day(day))
    }
    #[pyo3(signature = (message=None, started=None))]
    pub(crate) fn disconnect(&mut self, py: Python<'_>, message: Option<String>, started: Option<String>) {
        if let Some(replay) = &self.1 {
            replay.capture_invalidated(&self.0.lock(), py);
        }
        self.0.lock().disconnect(message, started);
    }
    #[getter]
    fn execution(&self) -> Option<String> {
        self.0.lock().execution().map(String::from)
    }
    fn prepare_execution(&mut self, id: &str) -> PyResult<()> {
        self.0.lock().prepare_execution(id).map_err(error)
    }
    fn execution_orders(&self, id: &str) -> Vec<PyOrder> {
        if self.0.lock().execution() != Some(id) {
            return Vec::new();
        }
        views(self.0.lock().result_orders(None).0)
    }
    fn end_execution(&mut self) {
        self.0.lock().end_execution();
    }
    #[getter]
    fn interruption(&self) -> Option<String> {
        self.0.lock().interruption().map(String::from)
    }
    fn begin_send(&mut self, symbol: String, reservation: Option<u64>) -> PyResult<Option<String>> {
        self.0.lock().begin_send(symbol, reservation).map_err(error)
    }
    fn end_send(&mut self, symbol: &str, execution: Option<&str>) -> bool {
        self.0.lock().end_send(symbol, execution)
    }
    #[getter]
    fn order_version(&self) -> u64 {
        self.0.lock().order_version()
    }
    #[getter]
    fn complete(&self) -> bool {
        self.0.lock().complete()
    }
    #[getter]
    fn error(&self) -> Option<String> {
        self.0.lock().error().map(String::from)
    }
    #[setter]
    fn set_error(&mut self, message: Option<String>) {
        self.0.lock().set_error(message)
    }
    pub(crate) fn invalidate_orders(&mut self, py: Python<'_>, message: String) {
        let version = self.0.lock().order_version();
        self.0.lock().invalidate_orders(message);
        if version != self.0.lock().order_version() {
            if let Some(replay) = &self.1 {
                replay.capture_invalidated(&self.0.lock(), py);
            }
        }
    }
    fn orders_idle(&self, reconciling: bool) -> bool {
        self.0.lock().orders_idle(reconciling)
    }
    fn initial_execution(&self, expected: Option<&str>, portfolio: bool) -> PyResult<Option<String>> {
        self.0.lock().initial_execution(expected, portfolio).map(|v|v.map(String::from)).map_err(error)
    }
    fn execution_revision(&mut self, execution: Option<&str>) -> PyResult<u64> {
        self.0.lock().execution_revision(execution).map_err(error)
    }
    fn require_order_session(&self, expected: Option<&str>) -> PyResult<()> {
        self.0.lock().require_order_session(expected).map_err(error)
    }
    fn require_execution(&self, execution: Option<&str>) -> PyResult<()> {
        self.0.lock().require_execution(execution).map_err(error)
    }
    fn check_submission(&self, symbol: &str) -> PyResult<()> {
        self.0.lock().check_submission(symbol).map_err(error)
    }
    fn install_assets(
        &mut self,
        py: Python<'_>,
        assets: &PyAssets,
        trading_day: Option<&str>,
        session: (Option<String>, Option<u64>),
        confirmed: Option<Vec<Py<PyTrade>>>,
        ctp: Option<PyCtpSnapshot<'_>>,
    ) -> PyResult<bool> {
        let basis = assets.basis()?;
        let confirmed = confirmed.map(|fills| {
            fills
                .into_iter()
                .map(|trade| trade.get().row.clone())
                .collect()
        });
        let market = ctp
            .as_ref()
            .map(|(totals, limit)| (totals.as_ref().map(|t| &t.0), *limit));
        let (_, pending) = self.cursor();
        let installed = self.0.lock()
            .install_assets(
                basis,
                trading_day.unwrap_or_default(),
                session,
                confirmed,
                market,
            )
            .map_err(error)?;
        if installed {
            self.publish_trades()?;
            if let Some(replay) = &self.1 {
                replay.capture_assets(&self.0.lock(), py);
                replay.capture_resolved(&self.0.lock(), py, pending);
            }
        }
        Ok(installed)
    }
    #[getter]
    fn basis_current(&self) -> bool {
        self.0.lock().basis_current()
    }
    #[getter]
    fn has_basis(&self) -> bool {
        self.0.lock().has_basis()
    }
    fn estimate_last(
        &mut self,py:Python<'_>,
        stock: bool,
        closed: bool,
        quotes: HashMap<String, assets::Quote>,
        window: assets::QuoteWindow,
    ) -> PyResult<Py<PyAny>> {
        use pyo3::IntoPyObjectExt;
        self.0.lock()
            .estimate_last(stock, closed, quotes, window)
            .map_err(error)?.into_py_any(py)
    }
    fn execution_position(
        &self,
        symbol: &str,
        execution: Option<&str>,
    ) -> PyResult<Option<PyQuantities>> {
        self.0.lock()
            .execution_position(symbol, execution)
            .map(|values| values.map(|row| PyQuantities { row }))
            .map_err(error)
    }
    pub(crate) fn read_assets(
        &self,
        py: Python<'_>,
        symbol: Option<&str>,
        execution: Option<&str>,
    ) -> PyResult<PyAssets> {
        PyAssets::view(py, self.0.lock().read_assets(symbol, execution).map_err(error)?)
    }
    fn refresh_cash(
        &mut self,
        py: Python<'_>,
        revision: u64,
        cash: (f64, f64),
        update: assets::CashUpdate<String>,
    ) -> PyResult<Option<PyAssets>> {
        let (stamp, raw, day, fee, currency, balance) = update;
        let result = self.0.lock()
            .refresh_cash(
                revision,
                cash,
                (stamp, raw.as_str().into(), day, fee, currency, balance),
            )
            .map_err(error)?
            .map(|view| PyAssets::view(py, view))
            .transpose()?;
        if result.is_some() {
            if let Some(replay) = &self.1 {
                replay.capture(py, None, |c| c.cash(cash, revision));
            }
        }
        Ok(result)
    }
    fn terminal_order(&self, key: Key) -> Option<PyOrder> {
        self.0.lock().terminal_order(key).map(PyOrder::from)
    }
    fn pending(&self, symbol: Option<&str>) -> Vec<PyOrder> {
        views(self.0.lock().pending(symbol))
    }
    #[getter]
    fn order_snapshot_version(&self) -> u64 {
        self.0.lock().order_snapshot_version()
    }
    #[getter]
    fn has_outstanding_orders(&self) -> bool {
        self.0.lock().session.has_outstanding()
    }
    fn order_snapshot(&self) -> OrderView<PyOrder, PyOrder> {
        let (active, resolved, complete, issue, version, sampled) = self.0.lock().order_snapshot();
        let active = active
            .into_iter()
            .map(|(row, execution)| {
                let mut order = PyOrder::from(row);
                order.execution_id = execution;
                order
            })
            .collect();
        (active, views(resolved), complete, issue, version, sampled)
    }
    fn expire_orders(&mut self, py: Python<'_>) {
        self.0.lock().expire_orders();
        if let Some(replay) = &self.1 {
            replay.capture_invalidated(&self.0.lock(), py);
        }
    }
    #[getter]
    fn invalidated_version(&self) -> u64 {
        self.0.lock().invalidated_version()
    }
    #[allow(clippy::too_many_arguments)]
    fn reconcile_orders(
        &mut self,
        py: Python<'_>,
        rows: Vec<Py<PyOrder>>,
        watermark: u64,
        drop_missing: bool,
        symbol: Option<&str>,
        sampled: String,
    ) -> PyResult<(Vec<usize>, Effects)> {
        let before = self.cursor();
        let (accepted, missing) = self.0.lock()
            .reconcile_orders(
                rows.iter().map(|o| o.get().row.clone()).collect(),
                watermark,
                drop_missing,
                symbol,
                sampled,
            )
            .map_err(error)?;
        if let Some(replay) = &self.1 {
            replay.capture_orders(&self.0.lock(), py, &rows, &accepted, missing);
        }
        Ok((accepted, self.effects(py, before)?))
    }
    fn confirm_order(
        &mut self,
        py: Python<'_>,
        key: Key,
        row: Option<&PyOrder>,
        watermark: u64,
        sampled: String,
        project: bool,
    ) -> PyResult<Confirmation> {
        let before = self.cursor();
        let (accepted, terminal, repair) = self.0.lock()
            .confirm_order(key, row.map(|o| o.row.clone()), watermark, sampled, project)
            .map_err(error)?;
        if let Some(row) = row.filter(|_| accepted) {
            if let Some(replay) = &self.1 {
                replay.capture_order(&self.0.lock(), py, row, "report");
            }
        }
        Ok((
            accepted,
            terminal.map(PyOrder::from),
            repair,
            self.effects(py, before)?,
        ))
    }
    #[pyo3(signature = (row, closing, queried, sampled, watermark=None))]
    fn report(
        &mut self,
        py: Python<'_>,
        row: &PyOrder,
        closing: Option<bool>,
        queried: bool,
        sampled: String,
        watermark: Option<u64>,
    ) -> PyResult<(bool, Effects)> {
        let before = self.cursor();
        let accepted = self.0.lock()
            .accept_report(row.row.clone(), closing, queried, false, watermark, sampled)
            .map_err(error)?;
        if accepted {
            if let Some(replay) = &self.1 {
                replay.capture_order(&self.0.lock(), py, row, "report");
            }
        }
        Ok((accepted, self.effects(py, before)?))
    }
    fn remember_metadata(&mut self, py:Python<'_>,key: Key, data: PyOrderMetadata) -> PyResult<Option<PyOrder>> {
        let (execution_id, intent_id, parent_order_id, position_side, context) = data;
        let context=(context.0,super::payload(context.1.bind(py).as_any())?.to_string());
        self.0.lock().remember_metadata(
            key.clone(),
            OrderMetadata {
                execution_id,
                intent_id,
                parent_order_id,
                position_side,
                context,
            },
        );
        self.publish_trades()?;
        Ok(self.terminal_order(key))
    }
    fn metadata(
        &self,
        py: Python<'_>,
        id: String,
        symbol: Option<String>,
    ) -> PyResult<Option<PyOrderMetadata>> {
        self.0.lock()
            .metadata(id, symbol)
            .map(|row| order_metadata(py, row)).transpose()
    }
    fn activity_symbols(&self) -> Vec<String> {
        self.0.lock().activity_symbols()
    }
    fn observe_order(&mut self, row: &PyOrder) {
        self.0.lock().observe_order(row.row.clone());
    }
    #[setter]
    fn set_trade_unit(&mut self, value: f64) {
        self.0.lock().trade_unit = Some(value);
    }
    fn historical_trade(&mut self, row: &PyTrade) -> PyResult<()> {
        self.0.lock().historical_trade(row.row.clone()).map_err(error)?;
        self.publish_trades()
    }
    fn order_trades(&self, key: Key) -> Vec<PyTrade> {
        views(self.0.lock().order_trades(key))
    }
    fn cancel_rejection(&self, event_id: String) -> Option<String> {
        self.0.lock().cancel_rejection(&event_id).map(String::from)
    }
    fn record_failure(&mut self, failure: Failure) {
        self.0.lock().record_failure(failure)
    }
    fn mark_query(&mut self, symbol: String, query: Query) {
        self.0.lock().mark_query(symbol, query)
    }
    fn activity_snapshot(&self, symbol: Option<&str>) -> ActivityView<PyOrder, PyTrade> {
        let (orders, trades, failures, started, capacity, dropped, query) =
            self.0.lock().activity_snapshot(symbol);
        (
            views(orders),
            views(trades),
            failures,
            started,
            capacity,
            dropped,
            query,
        )
    }
    #[setter]
    fn set_cash(&mut self, cash: (f64, f64)) -> PyResult<()> {
        self.0.lock().set_cash(cash).map_err(error)
    }
    #[getter]
    fn cash(&self) -> Option<(f64, f64)> {
        self.0.lock().cash()
    }
    #[getter]
    fn revision(&self) -> u64 {
        self.0.lock().revision()
    }
    fn invalidate(&mut self) {
        self.0.lock().invalidate()
    }
    #[getter]
    fn valid(&self) -> bool {
        self.0.lock().valid()
    }
    #[getter]
    fn settled(&self) -> bool {
        self.0.lock().settled()
    }
    #[getter]
    fn reconciling(&self) -> bool {
        self.0.lock().reconciling()
    }
    fn submit(&mut self, key: Key, volume: f64) -> bool {
        self.0.lock().submit(key, volume)
    }
    fn not_sent(&mut self, key: Key) {
        self.0.lock().not_sent(key)
    }
    #[pyo3(signature=(row, terms, report=None))]
    fn record_trade(
        slf: &Bound<'_, Self>,
        row: &PyTrade,
        terms: FillTerms,
        report: Option<(Py<PyOrder>, String)>,
    ) -> PyResult<(bool, Effects)> {
        // 参数转换可能执行 Python 代码，转换完成后再独占账本。
        let py = slf.py();
        let mut book = slf.try_borrow_mut()?;
        let paired = report.as_ref().map(|(o, _)| o.get());
        let mut before = book.cursor();
        let terms = match terms {
            FillTerms::Wallet(asset) => TradeTerms::Wallet(asset),
            FillTerms::Instrument((unit, cash_stock, require_close_split)) => {
                TradeTerms::Instrument {
                    unit,
                    cash_stock,
                    require_close_split,
                }
            }
        };
        let report = report
            .as_ref()
            .map(|(o, sampled)| (o.get().row.clone(), sampled.clone()));
        let delivered = book.0.lock()
            .record_trade(row.row.clone(), terms, report)
            .map_err(error)?;
        if let Some(replay) = &book.1 {
            replay.capture_fill(&book.0.lock(), py, row, paired, delivered, &mut before.1);
        }
        Ok((delivered, book.effects(py, before)?))
    }
    #[getter]
    fn symbols(&self) -> Vec<String> {
        self.0.lock().symbols().into_iter().map(String::from).collect()
    }
    #[pyo3(signature = (symbol=None))]
    fn readable(&self, symbol: Option<&str>) -> bool {
        self.0.lock().readable(symbol)
    }
    fn position_quantities(&self, symbol: &str) -> PyResult<PyQuantities> {
        self.0.lock()
            .position_quantities(symbol)
            .map(|row| PyQuantities { row })
            .map_err(error)
    }
    #[pyo3(signature = (symbol=None))]
    fn positions(&self, symbol: Option<&str>) -> Option<Vec<PyPosition>> {
        self.0.lock()
            .positions(symbol)
            .map(|rows| rows.into_iter().map(PyPosition::live).collect())
    }
    fn held_symbols(&self) -> PyResult<HashSet<String>> {
        self.0.lock().held_symbols().map_err(error)
    }
    fn net(&self, symbol: &str) -> PyResult<f64> {
        self.0.lock().net(symbol).map_err(error)
    }
    fn single_close_offset(
        &self,
        symbol: &str,
        sell: bool,
        volume: f64,
        policy: (String, HashMap<String, String>, String),
    ) -> PyResult<&'static str> {
        let (exchange, overrides, fallback) = policy;
        let rules = crate::futures_close::policy(symbol, &exchange, &overrides, fallback, &[]);
        axile_accounting::futures::single_offset(&self.0.lock(), symbol, sell, volume, &rules)
            .map_err(PyValueError::new_err)
    }
    fn closed_reason(&self) -> (&'static str, Option<&'static str>) {
        self.0.lock().closed_reason(false)
    }
    fn sending(&mut self, symbol: &str, token: u64) -> PyResult<()> {
        self.0.lock().sending(symbol, token).map_err(command_error)
    }
    // 客户端委托号是主键，柜台号可先于客户端号到达。仅在别名改变时构造新快照。
    #[pyo3(signature = (fact, sampled=None))]
    fn stock_report(
        &mut self,
        py: Python<'_>,
        fact: ClientReport,
        sampled: Option<String>,
    ) -> PyResult<(Option<ClientReport>, Effects)> {
        let mut before = self.cursor();
        let fact = self.identify_stock(py, fact)?;
        let mut deliver = true;
        match &fact {
            ClientReport::Order(order) => {
                if let Some(time) = sampled {
                    let accepted=self.0.lock()
                        .accept_report(order.get().row.clone(), None, false, false, None, time)
                        .map_err(error)?;
                    if accepted {
                        if let Some(replay) = &self.1 {
                            replay.capture_order(&self.0.lock(), py, order.get(), "report");
                        }
                    }
                }
            }
            ClientReport::Trade(trade) => {
                if sampled.is_some() {
                    deliver = self.0.lock()
                        .record_trade(
                            trade.get().row.clone(),
                            TradeTerms::Instrument {
                                unit: Some(1.),
                                cash_stock: true,
                                require_close_split: false,
                            },
                            None,
                        )
                        .map_err(error)?;
                    if let Some(replay) = &self.1 {
                        replay.capture_fill(&self.0.lock(), py, trade.get(), None, deliver, &mut before.1);
                    }
                }
            }
        }
        Ok((deliver.then_some(fact), self.effects(py, before)?))
    }

    #[pyo3(signature = (rows, key=None))]
    fn stock_reports(
        &mut self,
        py: Python<'_>,
        rows: Vec<ClientReport>,
        key: Option<Key>,
    ) -> PyResult<(Vec<ClientReport>, Effects)> {
        let before = self.cursor();
        let mut facts = rows
            .into_iter()
            .map(|row| self.identify_stock(py, row))
            .collect::<PyResult<Vec<_>>>()?;
        if let Some((symbol, id)) = key {
            let canonical = self.0.lock()
                .client_order_id(symbol.clone(), String::new(), id)
                .map_err(error)?;
            facts.retain(|fact| matches!(fact, ClientReport::Trade(t) if t.get().row.0.0 == symbol && t.get().row.1.0 == canonical));
        }
        Ok((facts, self.effects(py, before)?))
    }
    fn fail_send(&mut self, symbol: &str, token: u64, rejected: bool) -> PyResult<bool> {
        self.0.lock().fail_send(symbol, token, rejected).map_err(error)
    }
    fn submitted(
        &mut self,
        py: Python<'_>,
        symbol: &str,
        token: Option<u64>,
        row: &PyOrder,
        sampled: String,
    ) -> PyResult<Effects> {
        let before = self.cursor();
        self.0.lock()
            .submitted(symbol, token, row.row.clone(), sampled)
            .map_err(command_error)?;
        if let Some(replay) = &self.1 {
            replay.capture_order(&self.0.lock(), py, row, "submitted");
        }
        self.effects(py, before)
    }
    fn ctp_order_fields(&self, key: Key) -> Option<(axile_accounting::activity::CtpKey, String)> {
        self.0.lock().ctp_order_fields(&key)
    }
    fn stock_tick(&mut self, symbol: String, price: f64, timestamp: f64, stamp: String) {
        self.0.lock().stock_tick(symbol, price, timestamp, stamp)
    }
    fn clear_stock_ticks(&mut self) {
        self.0.lock().brokers.stock_ticks.clear()
    }
    fn index_order_identities(
        &mut self,
        py: Python<'_>,
        rows: Vec<Py<PyOrder>>,
    ) -> PyResult<Effects> {
        let before = self.cursor();
        for order in rows {
            let row = &order.get().row;
            self.0.lock()
                .session
                .associate_order(&row.0, &row.2)
                .map_err(error)?;
        }
        self.0.lock().settle_trades();
        self.effects(py, before)
    }
    fn identify_trade(&self, trade: &PyTrade) -> PyResult<PyTrade> {
        let mut row = trade.row.clone();
        axile_accounting::activity::normalize_fill(&mut row);
        row.1 .0 = self.0.lock()
            .trade_order(&row)
            .ok_or_else(|| error(runtime("成交缺少唯一可验证的订单关联")))?;
        Ok(row.into())
    }
    fn orders_blocked(&self) -> bool {
        self.0.lock().blocked()
    }
    fn estimate_ctp(
        &mut self,py:Python<'_>,
        revision: u64,
        day: String,
        limit: f64,
        inputs: HashMap<String, valuation::CtpInput>,
    ) -> PyResult<Py<PyAny>> {
        use pyo3::IntoPyObjectExt;
        self.0.lock().estimate_ctp(revision, day, limit, inputs).into_py_any(py)
    }
    fn wallet_mark(&mut self, symbol: String, price: f64, time: i64, now: i64, age: u64) {
        self.0.lock().wallet_mark(symbol, price, time, now, age)
    }
    fn clear_marks(&mut self, symbol: Option<&str>) {
        self.0.lock().clear_marks(symbol)
    }
    fn estimate_wallet(&mut self, py:Python<'_>, now: i64, age: u64) -> PyResult<Py<PyAny>> {
        use pyo3::IntoPyObjectExt;
        self.0.lock().estimate_wallet(now, age).into_py_any(py)
    }
    fn wallet_snapshot(
        &mut self,
        py: Python<'_>,
        wallet: WalletSnapshot,
        funds: WalletFunds<String>,
        details: Vec<WalletDetail<String>>,
        revision: u64,
        scope: (Option<String>, bool),
    ) -> PyResult<Option<PyAssets>> {
        let (equity, available, observed, raw, generation) = funds;
        let funds = (equity, available, observed, raw.as_str().into(), generation);
        let details = details
            .into_iter()
            .map(|(row, pnl, stamp, notional, raw)| {
                (row, pnl, stamp, notional, raw.as_str().into())
            })
            .collect();
        let result = self.0.lock()
            .wallet_snapshot(wallet, funds, details, revision, scope)
            .map_err(error)?
            .map(|view| PyAssets::view(py, view))
            .transpose()?;
        if result.is_some() {
            if let Some(replay) = &self.1 {
                replay.capture_assets(&self.0.lock(), py);
            }
        }
        Ok(result)
    }
    fn wallet_update(
        &mut self,
        py: Python<'_>,
        mut updates: Vec<BalanceUpdate>,
        mut positions: Vec<WalletRow>,
        time: i64,
        order: bool,
    ) -> PyResult<bool> {
        let accepted = self.0.lock()
            .wallet_update(&mut updates, &mut positions, time, order)
            .map_err(error)?;
        if let Some(replay) = self.1.as_ref().filter(|_| accepted) {
            replay.capture(py, None, |c| c.wallet(positions.iter(), &updates));
        }
        Ok(accepted)
    }
}

use axile_accounting::brokers::Turnover;
type PyCtpSnapshot<'a> = (Option<PyRef<'a, PyTurnover>>, f64);
#[pyclass(name = "Turnover", module = "axile.shared._native._trading")]
pub(super) struct PyTurnover(Turnover);
#[pymethods]
impl PyTurnover {
    #[staticmethod]
    fn aggregate(assets: &PyAssets) -> Option<Self> {
        Turnover::new(assets.turnover()).map(Self)
    }
}
