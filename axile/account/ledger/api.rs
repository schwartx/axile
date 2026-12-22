//! 独立账本供离线回放与校验使用，不接受运行中账户的引用。
use super::facts::PyQuantities;
use super::Ledger;
use super::{
    assets::{PyAssets, PyPosition},
    facts::{PyOrder, PyTrade},
};
use crate::runtime::{codec::observed, replay};
use axile_accounting::engine;
use axile_accounting::resident::*;
use axile_accounting::session::OrderMetadata;
use axile_accounting::wallet::{WalletDetail, WalletFunds, WalletSnapshot};
use pyo3::{
    exceptions::{PyRuntimeError, PyValueError},
    prelude::*,
};
use std::sync::Arc;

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

impl Ledger {
    pub(crate) fn bind_replay(&self, py: Python<'_>, capture: Option<Py<replay::Capture>>) {
        let binding =
            capture.map(|handle| Arc::new(replay::Binding::standalone(py, handle, &self.lock())));
        self.set_replay(binding);
    }
    pub(crate) fn submitted(
        &self,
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
            replay.capture_order(&self.lock(), row, "submitted");
        }
        Ok(self.finish(before)?)
    }
}

pyo3::create_exception!(_trading, AccountRevisionChanged, PyRuntimeError);

#[pyclass(frozen, module = "axile.shared._native._trading")]
pub(crate) struct StandaloneReports {
    pub(crate) ledger: Ledger,
}

impl StandaloneReports {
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
            replay.capture_fill(&self.ledger.lock(), row, order, delivered, &mut before.1);
        }
        self.ledger.finish(before)?;
        Ok(delivered)
    }
}

#[pymethods]
impl StandaloneReports {
    #[new]
    fn new(py: Python<'_>) -> PyResult<Self> {
        Ok(Self {
            ledger: Ledger::new(Some(observed(py, None)?)),
        })
    }

    fn disconnected(&self, py: Python<'_>, reason: String) -> PyResult<()> {
        let stamp = observed(py, None)?;
        self.ledger.capture_invalidated(self.ledger.lock());
        self.ledger.lock().disconnect(Some(reason), Some(stamp));
        Ok(())
    }
    #[getter]
    fn order_version(&self) -> u64 {
        self.ledger.lock().order_version()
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
        assets: Py<PyAssets>,
        execution: Option<String>,
        revision: Option<u64>,
        confirmed: Option<Vec<Py<PyTrade>>>,
        settlement: Option<PySettlement<'_>>,
        cash_stock: bool,
        trading_day: Option<&str>,
    ) -> PyResult<Py<PyAssets>> {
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
            replay.capture_assets(&self.ledger.lock());
            replay.capture_resolved(&self.ledger.lock(), pending);
        }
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
            replay.capture_orders(&self.ledger.lock(), &rows, &accepted, missing);
        }
        self.ledger.finish(before)?;
        Ok(accepted)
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
                replay.capture_order(&self.ledger.lock(), row, "report");
            }
        }

        self.ledger.finish(before)?;
        Ok(accepted)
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
    fn order(&self, key: Key) -> Option<PyOrder> {
        let book = self.ledger.lock();
        let order = book.session.get(&key)?;
        Some(order.row(&key).into())
    }
    fn index_order_identities(&self, rows: Vec<Py<PyOrder>>) -> PyResult<()> {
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
        self.ledger.finish(before)?;
        Ok(())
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
                replay.capture_assets(&self.ledger.lock());
            }
        }
        Ok(result)
    }
    fn order_snapshot(&self) -> OrderView<PyOrder, PyOrder> {
        let (active, resolved, complete, issue, version, sampled) =
            self.ledger.lock().order_snapshot();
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
    fn bind_replay(&self, py: Python<'_>, capture: Option<Py<replay::Capture>>) {
        self.ledger.bind_replay(py, capture)
    }
    fn accept_submission(
        &self,
        py: Python<'_>,
        symbol: &str,
        token: Option<u64>,
        order: &PyOrder,
    ) -> PyResult<()> {
        self.ledger
            .submitted(symbol, token, order, observed(py, None)?)?;
        Ok(())
    }
    fn prepare_execution(&self, id: &str) -> PyResult<()> {
        self.ledger.lock().prepare_execution(id).map_err(error)
    }
    fn end_execution(&self) {
        self.ledger.lock().end_execution();
    }
    fn begin_send(&self, symbol: String, reservation: Option<u64>) -> PyResult<Option<String>> {
        self.ledger
            .lock()
            .begin_send(symbol, reservation)
            .map_err(error)
    }
    fn end_send(&self, symbol: &str, execution: Option<&str>) -> bool {
        self.ledger.lock().end_send(symbol, execution)
    }
    #[getter]
    fn order_snapshot_version(&self) -> u64 {
        self.ledger.lock().order_snapshot_version()
    }
    fn remember_metadata(
        &self,
        py: Python<'_>,
        key: Key,
        data: PyOrderMetadata,
    ) -> PyResult<Option<PyOrder>> {
        let (execution_id, intent_id, parent_order_id, position_side, context) = data;
        let context = (
            context.0,
            crate::runtime::codec::payload(context.1.bind(py).as_any())?.to_string(),
        );
        Ok(self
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
    fn historical_trade(&self, row: &PyTrade) -> PyResult<()> {
        self.ledger
            .lock()
            .historical_trade(row.row.clone(), None)
            .map_err(error)?;
        Ok(self.ledger.publish_trades()?)
    }
    #[pyo3(signature = (symbol=None))]
    fn positions(&self, symbol: Option<&str>) -> Option<Vec<PyPosition>> {
        self.ledger
            .lock()
            .positions(symbol)
            .map(|rows| rows.into_iter().map(PyPosition::live).collect())
    }
    fn orders_blocked(&self) -> bool {
        self.ledger.lock().blocked()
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
