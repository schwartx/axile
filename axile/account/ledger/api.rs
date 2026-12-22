//! 柜台回报在原生账本中核对，释放账本锁后再通知账户。
use super::facts::PyQuantities;
use super::Ledger;
use super::{
    assets::{PyAssets, PyPosition},
    facts::{PyOrder, PyTrade},
};
use crate::runtime::{codec::observed, replay, Account};
use axile_accounting::engine;
use axile_accounting::session::OrderMetadata;
use axile_accounting::wallet::{BalanceUpdate, WalletDetail, WalletFunds, WalletSnapshot};
use axile_accounting::{resident::*, WalletRow};
use pyo3::{
    exceptions::{PyRuntimeError, PyValueError},
    prelude::*,
};
use std::sync::{Arc, Weak};

type PyOrderMetadata = (
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    (String, pyo3::Py<pyo3::types::PyDict>),
);

pub(crate) fn views<T, V: From<T>>(rows: Vec<T>) -> Vec<V> {
    rows.into_iter().map(V::from).collect()
}

pub(crate) fn error(e: Error) -> PyErr {
    match e {
        Error::Invalid(s) => PyValueError::new_err(s),
        Error::Runtime(s) => PyRuntimeError::new_err(s),
    }
}

// PyErr 延迟到归还账本借用后再构造 Python 异常。不能在这里触发可能释放 GIL 的异常归一化。
pyo3::create_exception!(_trading, CommandError, PyRuntimeError);

pub(crate) fn command_error(e: impl Into<engine::Failure>) -> PyErr {
    let f = e.into();
    CommandError::new_err((f.message, f.code, f.retry_after))
}

type Cursor = ((u64, u64, bool), replay::Cursor);

impl Ledger {
    // 回放只需检查本次调用前尚未归属的键，不保留第二份成交。
    fn cursor(&self) -> Cursor {
        let book = self.lock();
        (
            book.change_cursor(),
            self.replay()
                .map(|replay| replay.cursor(&book))
                .unwrap_or_default(),
        )
    }

    pub(super) fn capture_invalidated(&self, book: std::sync::MutexGuard<'_, Resident>) {
        if let Some(replay) = self.replay() {
            let keys: Vec<_> = book.session.active_keys().cloned().collect();
            // 录制可能调用 Python 时钟，先释放账本锁。
            drop(book);
            replay.capture_invalidated(&keys);
        }
    }

    fn replay(&self) -> Option<Arc<replay::Binding>> {
        self.inner.replay.lock().unwrap().clone()
    }

    fn finish(&self, py: Python<'_>, before: Cursor) -> PyResult<bool> {
        self.publish_trades()?;
        if let Some(replay) = self.replay() {
            replay.capture_resolved(&self.lock(), py, before.1);
        }
        Ok(self.lock().change_cursor() != before.0)
    }
    pub(crate) fn bind_replay(&self, py: Python<'_>, capture: Option<Py<replay::Capture>>) {
        let binding =
            capture.map(|handle| Arc::new(replay::Binding::new(py, handle, &self.lock())));
        *self.inner.replay.lock().unwrap() = binding;
    }
    pub(crate) fn submitted(
        &self,
        py: Python<'_>,
        symbol: &str,
        token: Option<u64>,
        row: &PyOrder,
        sampled: String,
    ) -> PyResult<bool> {
        let before = self.cursor();
        self.lock()
            .submitted(symbol, token, row.row.clone(), sampled)
            .map_err(command_error)?;
        if let Some(replay) = self.replay() {
            replay.capture_order(&self.lock(), py, row, "submitted");
        }
        self.finish(py, before)
    }
}

pyo3::create_exception!(_trading, AccountRevisionChanged, PyRuntimeError);

#[pyclass(frozen, subclass, module = "axile.shared._native._trading")]
pub(crate) struct BrokerReports {
    pub(crate) ledger: Ledger,
    owner: Weak<Account>,
}

impl BrokerReports {
    pub(crate) fn new(account: &Arc<Account>) -> Self {
        Self {
            ledger: account.ledger.clone(),
            owner: Arc::downgrade(account),
        }
    }

    fn changed(&self, source: &str) {
        if let Some(account) = self.owner.upgrade() {
            account.changed(source);
        }
    }

    fn finish(&self, py: Python<'_>, before: Cursor) -> PyResult<()> {
        if self.ledger.finish(py, before)? {
            if let Some(account) = self.owner.upgrade() {
                account.orders_changed();
            }
        }
        Ok(())
    }

    fn fill(
        &self,
        py: Python<'_>,
        row: &PyTrade,
        terms: TradeTerms,
        order: Option<&PyOrder>,
    ) -> PyResult<bool> {
        let report = match order {
            Some(o) => Some((o.row.clone(), observed(py, None)?)),
            None => None,
        };
        let mut before = self.ledger.cursor();
        let delivered = self
            .ledger
            .lock()
            .record_trade(row.row.clone(), terms, report)
            .map_err(error)?;
        if let Some(replay) = self.ledger.replay() {
            replay.capture_fill(
                &self.ledger.lock(),
                py,
                row,
                order,
                delivered,
                &mut before.1,
            );
        }
        self.finish(py, before)?;
        Ok(delivered)
    }

    fn session_invalidated(&self, reason: String) -> PyResult<()> {
        if let Some(account) = self.owner.upgrade() {
            account.disconnect_execution(reason);
            account.risk.interrupt()?;
            account.session_changed();
        }
        Ok(())
    }
}

#[pymethods]
impl BrokerReports {
    fn missing_orders(&self) -> Vec<Key> {
        self.ledger
            .lock()
            .missing_orders()
            .into_iter()
            .map(|(s, k)| (s.to_owned(), k.to_owned()))
            .collect()
    }
    fn needs_fills(&self, totals: &PyTurnover) -> bool {
        self.ledger.lock().needs_fills(&totals.0)
    }

    fn trading_day(&self, day: String) -> PyResult<()> {
        if self.ledger.trading_day(day)? {
            self.session_invalidated("交易日切换，等待账户同步".into())?;
        }
        Ok(())
    }
    fn disconnected(&self, py: Python<'_>, reason: String) -> PyResult<()> {
        let stamp = observed(py, None)?;
        self.ledger.capture_invalidated(self.ledger.lock());
        self.ledger
            .lock()
            .disconnect(Some(reason.clone()), Some(stamp));
        self.session_invalidated(reason)
    }
    fn orders_uncertain(&self, message: &str) {
        self.ledger.invalidate_orders(message);
        if let Some(account) = self.owner.upgrade() {
            account.session_changed();
            account.orders_changed();
        }
    }
    fn invalidate_assets(&self) {
        self.ledger.lock().invalidate();
        self.changed("BALANCE");
    }
    fn quote_changed(&self) {
        self.changed("QUOTE");
    }
    #[allow(clippy::too_many_arguments)]
    #[pyo3(signature=(operation,symbol,order_id,message,*,event_id=None,outcome="unknown"))]
    fn report_failure(
        &self,
        py: Python<'_>,
        operation: String,
        symbol: String,
        order_id: Option<String>,
        message: String,
        event_id: Option<String>,
        outcome: &str,
    ) -> PyResult<()> {
        let stamp = observed(py, None)?;
        self.ledger.lock().record_failure((
            event_id.unwrap_or_else(crate::runtime::id),
            operation,
            outcome.into(),
            symbol,
            order_id,
            message,
            stamp,
        ));
        self.changed("FAILURE");
        Ok(())
    }
    #[getter]
    fn execution(&self) -> Option<String> {
        self.ledger.lock().execution().map(String::from)
    }
    #[getter]
    fn order_version(&self) -> u64 {
        self.ledger.lock().order_version()
    }
    #[getter]
    fn complete(&self) -> bool {
        self.ledger.lock().complete()
    }
    fn orders_idle(&self, reconciling: bool) -> bool {
        self.ledger.lock().orders_idle(reconciling)
    }
    fn initial_execution(
        &self,
        expected: Option<&str>,
        portfolio: bool,
    ) -> PyResult<Option<String>> {
        self.ledger
            .lock()
            .initial_execution(expected, portfolio)
            .map(|id| id.map(String::from))
            .map_err(error)
    }
    fn execution_revision(&self, execution: Option<&str>) -> PyResult<u64> {
        self.ledger
            .lock()
            .execution_revision(execution)
            .map_err(error)
    }
    fn require_order_session(&self, expected: Option<&str>) -> PyResult<()> {
        self.ledger
            .lock()
            .require_order_session(expected)
            .map_err(error)
    }

    #[allow(clippy::too_many_arguments)]
    #[pyo3(signature=(assets,execution,*,revision=None,confirmed=None,settlement=None,cash_stock=false,trading_day=None))]
    fn on_assets(
        &self,
        py: Python<'_>,
        assets: Py<PyAssets>,
        execution: Option<String>,
        revision: Option<u64>,
        confirmed: Option<Vec<Py<PyTrade>>>,
        settlement: Option<PySettlement<'_>>,
        cash_stock: bool,
        trading_day: Option<&str>,
    ) -> PyResult<Py<PyAssets>> {
        let topic = if confirmed.is_some() {
            "ORDER"
        } else {
            "BALANCE"
        };
        let basis = assets.get().basis()?;
        let confirmed = confirmed.map(|fills| {
            fills
                .into_iter()
                .map(|trade| trade.get().row.clone())
                .collect()
        });
        let market = settlement
            .as_ref()
            .map(|(totals, limit)| (totals.as_ref().map(|t| &t.0), *limit));
        let (_, pending) = self.ledger.cursor();
        let installed = self
            .ledger
            .lock()
            .install_assets(
                basis,
                trading_day.unwrap_or_default(),
                (execution, revision),
                confirmed,
                cash_stock,
                market,
            )
            .map_err(error)?;
        if !installed {
            return Err(AccountRevisionChanged::new_err(
                "账户执行已开始或委托成交未对齐，无法采纳本次快照",
            ));
        }
        self.ledger.publish_trades()?;
        if let Some(replay) = self.ledger.replay() {
            replay.capture_assets(&self.ledger.lock(), py);
            replay.capture_resolved(&self.ledger.lock(), py, pending);
        }
        self.changed(topic);
        Ok(assets)
    }
    #[getter]
    fn basis_current(&self) -> bool {
        self.ledger.lock().basis_current()
    }
    fn execution_position(
        &self,
        symbol: &str,
        execution: Option<&str>,
    ) -> PyResult<Option<PyQuantities>> {
        self.ledger
            .lock()
            .execution_position(symbol, execution)
            .map(|values| values.map(|row| PyQuantities { row }))
            .map_err(error)
    }
    fn read_assets(
        &self,
        py: Python<'_>,
        symbol: Option<&str>,
        execution: Option<&str>,
    ) -> PyResult<PyAssets> {
        PyAssets::view(py, self.ledger.assets(symbol, execution).map_err(error)?)
    }

    #[allow(clippy::too_many_arguments)]
    #[pyo3(signature=(revision,total,available,*,trading_day="",commission=None,commission_currency=None,cash_balance=None,raw=""))]
    fn on_cash(
        &self,
        py: Python<'_>,
        revision: u64,
        total: f64,
        available: f64,
        trading_day: &str,
        commission: Option<f64>,
        commission_currency: Option<String>,
        cash_balance: Option<(Option<f64>, Option<f64>)>,
        raw: &str,
    ) -> PyResult<PyAssets> {
        let us = crate::runtime::codec::time_us(py)?;
        let stamp = (
            axile_storage::utc_observation(us).map_err(PyValueError::new_err)?,
            us as f64 / 1000.,
        );
        let cash = (total, available);
        let row = self
            .ledger
            .lock()
            .refresh_cash(
                revision,
                cash,
                (
                    stamp,
                    raw.into(),
                    trading_day.into(),
                    commission,
                    commission_currency,
                    cash_balance,
                ),
            )
            .map_err(error)?
            .map(super::snapshot::own_assets)
            .ok_or_else(|| {
                AccountRevisionChanged::new_err("资金查询期间委托或成交发生变化，请重新读取账户")
            })?;
        let result = PyAssets::view(py, row)?;
        if let Some(replay) = self.ledger.replay() {
            replay.capture_cash(py, cash, revision);
        }
        self.changed("BALANCE");
        Ok(result)
    }
    fn pending(&self, symbol: Option<&str>) -> Vec<PyOrder> {
        views(self.ledger.lock().pending(symbol))
    }
    #[pyo3(signature=(rows,watermark,*,drop_missing=false,symbol=None))]
    fn on_orders(
        &self,
        py: Python<'_>,
        rows: Vec<Py<PyOrder>>,
        watermark: u64,
        drop_missing: bool,
        symbol: Option<&str>,
    ) -> PyResult<Vec<usize>> {
        let sampled = observed(py, None)?;
        let before = self.ledger.cursor();
        let (accepted, missing) = self
            .ledger
            .lock()
            .reconcile_orders(
                rows.iter().map(|o| o.get().row.clone()).collect(),
                watermark,
                drop_missing,
                symbol,
                sampled,
            )
            .map_err(error)?;
        if let Some(replay) = self.ledger.replay() {
            replay.capture_orders(&self.ledger.lock(), py, &rows, &accepted, missing);
        }
        self.finish(py, before)?;
        Ok(accepted)
    }
    fn on_confirmation(
        &self,
        py: Python<'_>,
        key: Key,
        row: Option<&PyOrder>,
        watermark: u64,
        project: bool,
    ) -> PyResult<(Option<PyOrder>, bool)> {
        let sampled = observed(py, None)?;
        let before = self.ledger.cursor();
        let (accepted, terminal, repair) = self
            .ledger
            .lock()
            .confirm_order(key, row.map(|o| o.row.clone()), watermark, sampled, project)
            .map_err(error)?;
        if let Some(row) = row.filter(|_| accepted) {
            if let Some(replay) = self.ledger.replay() {
                replay.capture_order(&self.ledger.lock(), py, row, "report");
            }
        }

        self.finish(py, before)?;
        Ok((terminal.map(PyOrder::from), repair))
    }
    fn on_order(&self, py: Python<'_>, row: &PyOrder) -> PyResult<bool> {
        let sampled = observed(py, None)?;
        let before = self.ledger.cursor();
        let accepted = self
            .ledger
            .lock()
            .accept_report(row.row.clone(), None, false, false, None, sampled)
            .map_err(error)?;
        if accepted {
            if let Some(replay) = self.ledger.replay() {
                replay.capture_order(&self.ledger.lock(), py, row, "report");
            }
        }

        self.finish(py, before)?;
        Ok(accepted)
    }
    #[setter]
    fn set_trade_unit(&self, value: f64) {
        self.ledger.lock().trade_unit = Some(value);
    }
    fn order_trades(&self, key: Key) -> Vec<PyTrade> {
        views(self.ledger.lock().order_trades(key))
    }
    #[getter]
    fn revision(&self) -> u64 {
        self.ledger.lock().revision()
    }

    #[pyo3(signature=(row, *, unit=None, cash_stock=false, require_close_split=false, order=None))]
    fn on_trade(
        &self,
        py: Python<'_>,
        row: &PyTrade,
        unit: Option<f64>,
        cash_stock: bool,
        require_close_split: bool,
        order: Option<&PyOrder>,
    ) -> PyResult<bool> {
        self.fill(
            py,
            row,
            TradeTerms::Instrument {
                unit,
                cash_stock,
                require_close_split,
            },
            order,
        )
    }
    fn on_wallet_trade(
        &self,
        py: Python<'_>,
        row: &PyTrade,
        asset: String,
        order: Option<&PyOrder>,
    ) -> PyResult<bool> {
        self.fill(py, row, TradeTerms::Wallet(asset), order)
    }
    fn resolve_order_ids(
        &self,
        py: Python<'_>,
        rows: Vec<(String, String, String)>,
    ) -> PyResult<Vec<String>> {
        let before = self.ledger.cursor();
        let ids = self.ledger.lock().resolve_order_ids(rows).map_err(error)?;
        self.finish(py, before)?;
        Ok(ids)
    }

    fn order(&self, key: Key) -> Option<PyOrder> {
        let book = self.ledger.lock();
        let order = book.session.get(&key)?;
        Some(order.row(&key).into())
    }
    fn index_order_identities(&self, py: Python<'_>, rows: Vec<Py<PyOrder>>) -> PyResult<()> {
        let before = self.ledger.cursor();
        for order in rows {
            let row = &order.get().row;
            self.ledger
                .lock()
                .session
                .associate_order(&row.0, &row.2)
                .map_err(error)?;
        }
        self.ledger.lock().settle_trades();
        self.finish(py, before)
    }
    fn identify_trade(&self, trade: &PyTrade) -> PyResult<PyTrade> {
        let mut row = trade.row.clone();
        axile_accounting::activity::normalize_fill(&mut row);
        row.1 .0 = self
            .ledger
            .lock()
            .trade_order(&row)
            .ok_or_else(|| error(runtime("成交缺少唯一可验证的订单关联")))?;
        Ok(row.into())
    }
    fn wallet_snapshot(
        &self,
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
        let result = self
            .ledger
            .lock()
            .wallet_snapshot(wallet, funds, details, revision, scope)
            .map_err(error)?
            .map(super::snapshot::own_assets);
        let result = result.map(|view| PyAssets::view(py, view)).transpose()?;
        if result.is_some() {
            if let Some(replay) = self.ledger.replay() {
                replay.capture_assets(&self.ledger.lock(), py);
            }
        }
        if result.is_some() {
            self.changed("BALANCE");
        }
        Ok(result)
    }
    fn wallet_update(
        &self,
        py: Python<'_>,
        mut updates: Vec<BalanceUpdate>,
        mut positions: Vec<WalletRow>,
        time: i64,
        order: bool,
    ) -> PyResult<bool> {
        let accepted = self
            .ledger
            .lock()
            .wallet_update(&mut updates, &mut positions, time, order)
            .map_err(error)?;
        if let Some(replay) = self.ledger.replay().filter(|_| accepted) {
            replay.capture_wallet(py, &positions, &updates);
        }
        if accepted {
            self.changed("BALANCE");
        }
        Ok(accepted)
    }
}

// 临时验证和离线回放使用独立状态，不能接管运行中账户的执行。
#[pyclass(extends=BrokerReports, frozen, module="axile.shared._native._trading")]
pub(crate) struct StandaloneReports;

#[pymethods]
impl StandaloneReports {
    #[new]
    fn new(py: Python<'_>) -> PyResult<PyClassInitializer<Self>> {
        Ok(PyClassInitializer::from(BrokerReports {
            ledger: Ledger::new(Some(observed(py, None)?)),
            owner: Weak::new(),
        })
        .add_subclass(Self))
    }
    fn order_snapshot(slf: &Bound<'_, Self>) -> OrderView<PyOrder, PyOrder> {
        let (active, resolved, complete, issue, version, sampled) =
            slf.as_super().get().ledger.lock().order_snapshot();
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
    fn bind_replay(slf: &Bound<'_, Self>, py: Python<'_>, capture: Option<Py<replay::Capture>>) {
        slf.as_super().get().ledger.bind_replay(py, capture)
    }
    fn accept_submission(
        slf: &Bound<'_, Self>,
        py: Python<'_>,
        symbol: &str,
        token: Option<u64>,
        order: &PyOrder,
    ) -> PyResult<()> {
        slf.as_super()
            .get()
            .ledger
            .submitted(py, symbol, token, order, observed(py, None)?)?;
        Ok(())
    }
    fn prepare_execution(slf: &Bound<'_, Self>, id: &str) -> PyResult<()> {
        slf.as_super()
            .get()
            .ledger
            .lock()
            .prepare_execution(id)
            .map_err(error)
    }
    fn end_execution(slf: &Bound<'_, Self>) {
        slf.as_super().get().ledger.lock().end_execution();
    }
    fn begin_send(
        slf: &Bound<'_, Self>,
        symbol: String,
        reservation: Option<u64>,
    ) -> PyResult<Option<String>> {
        slf.as_super()
            .get()
            .ledger
            .lock()
            .begin_send(symbol, reservation)
            .map_err(error)
    }
    fn end_send(slf: &Bound<'_, Self>, symbol: &str, execution: Option<&str>) -> bool {
        slf.as_super()
            .get()
            .ledger
            .lock()
            .end_send(symbol, execution)
    }
    #[getter]
    fn order_snapshot_version(slf: &Bound<'_, Self>) -> u64 {
        slf.as_super().get().ledger.lock().order_snapshot_version()
    }
    fn remember_metadata(
        slf: &Bound<'_, Self>,
        py: Python<'_>,
        key: Key,
        data: PyOrderMetadata,
    ) -> PyResult<Option<PyOrder>> {
        let (execution_id, intent_id, parent_order_id, position_side, context) = data;
        let context = (
            context.0,
            crate::runtime::codec::payload(context.1.bind(py).as_any())?.to_string(),
        );
        Ok(slf
            .as_super()
            .get()
            .ledger
            .record_metadata(
                key,
                OrderMetadata {
                    execution_id,
                    intent_id,
                    parent_order_id,
                    position_side,
                    context,
                },
            )?
            .map(PyOrder::from))
    }
    fn historical_trade(slf: &Bound<'_, Self>, row: &PyTrade) -> PyResult<()> {
        slf.as_super()
            .get()
            .ledger
            .lock()
            .historical_trade(row.row.clone(), None)
            .map_err(error)?;
        Ok(slf.as_super().get().ledger.publish_trades()?)
    }
    #[pyo3(signature = (symbol=None))]
    fn positions(slf: &Bound<'_, Self>, symbol: Option<&str>) -> Option<Vec<PyPosition>> {
        slf.as_super()
            .get()
            .ledger
            .lock()
            .positions(symbol)
            .map(|rows| rows.into_iter().map(PyPosition::live).collect())
    }
    fn orders_blocked(slf: &Bound<'_, Self>) -> bool {
        slf.as_super().get().ledger.lock().blocked()
    }
}

use axile_accounting::Turnover;
type PySettlement<'a> = (Option<PyRef<'a, PyTurnover>>, f64);
#[pyclass(name = "Turnover", module = "axile.shared._native._trading")]
pub(crate) struct PyTurnover(Turnover);
#[pymethods]
impl PyTurnover {
    #[staticmethod]
    fn aggregate(assets: &PyAssets) -> Option<Self> {
        Turnover::new(assets.turnover()).map(Self)
    }
}
