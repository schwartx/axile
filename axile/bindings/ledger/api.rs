//! 独立账本供离线回放与校验使用，不接受运行中账户的引用。
use super::facts::PyQuantities;
use super::Ledger;
use super::{
    assets::{PyAssets, PyPosition},
    facts::{PyOrder, PyTrade},
};
use crate::bindings::{codec::observed, replay};
use axile_accounting::resident::*;
use axile_accounting::session::OrderMetadata;
use axile_accounting::wallet::{WalletDetail, WalletFunds, WalletSnapshot};
use pyo3::{
    exceptions::{PyRuntimeError, PyValueError},
    prelude::*,
};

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
        let (mut book, mut before) = self.ledger.begin_report();
        let delivered = book
            .record_trade(row.row.clone(), terms, report)
            .map_err(error)?;
        if let Some(replay) = self.ledger.replay() {
            replay.capture_fill(
                &book,
                &row.row,
                order.map(|o| &o.row.0),
                order.map(|o| &o.0),
                delivered,
                &mut before.1,
            );
        }
        self.ledger
            .finish_report(book, before)
            .map_err(crate::bindings::error::to_py)?;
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
        self.ledger.disconnect(Some(reason), stamp);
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
        let (mut book, before) = self.ledger.begin_report();
        let installed = book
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
        if let Some(replay) = self.ledger.replay() {
            replay.capture_assets(&book);
        }
        self.ledger
            .finish_report(book, before)
            .map_err(crate::bindings::error::to_py)?;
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
        let (mut book, before) = self.ledger.begin_report();
        let (accepted, missing) = book
            .reconcile_orders(
                rows.iter().map(|o| o.get().row.clone()).collect(),
                watermark,
                drop_missing,
                symbol,
                sampled,
            )
            .map_err(error)?;
        if let Some(replay) = self.ledger.replay() {
            for &i in &accepted {
                let row = rows[i].get();
                replay.capture_order(&book, &row.row.0, Some(row), "report");
            }
            replay.capture_invalidated(&missing);
        }
        self.ledger
            .finish_report(book, before)
            .map_err(crate::bindings::error::to_py)?;
        Ok(accepted)
    }
    fn on_order(&self, py: Python<'_>, row: &PyOrder) -> PyResult<bool> {
        let sampled = observed(py, None)?;
        let (mut book, before) = self.ledger.begin_report();
        let accepted = book
            .accept_report(row.row.clone(), None, false, None, sampled)
            .map_err(error)?;
        if accepted {
            if let Some(replay) = self.ledger.replay() {
                replay.capture_order(&book, &row.row.0, Some(row), "report");
            }
        }

        self.ledger
            .finish_report(book, before)
            .map_err(crate::bindings::error::to_py)?;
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
        let (mut book, before) = self.ledger.begin_report();
        for order in rows {
            let row = &order.get().row;
            book.session
                .associate_order(&row.0, &row.2)
                .map_err(error)?;
        }
        book.settle_trades();
        self.ledger
            .finish_report(book, before)
            .map_err(crate::bindings::error::to_py)?;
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
        funds: &Bound<'_, PyAny>,
        details: Vec<WalletDetail>,
        revision: u64,
        scope: (Option<String>, bool),
    ) -> PyResult<Option<PyAssets>> {
        let funds = if funds.len()? == 4 {
            let (total, cash, time, version) = funds.extract()?;
            (total, cash, time, version, None)
        } else {
            funds.extract::<WalletFunds>()?
        };
        let view = {
            let mut book = self.ledger.lock();
            if !book
                .wallet_snapshot(wallet, funds, details, revision, scope)
                .map_err(error)?
            {
                return Ok(None);
            }
            let view = super::snapshot::own_assets(book.read_assets(None, None).map_err(error)?);
            if let Some(replay) = self.ledger.replay() {
                replay.capture_basis(&view);
            }
            view
        };
        PyAssets::view(py, view).map(Some)
    }
    fn order_snapshot(&self) -> OrderView<PyOrder, PyOrder> {
        let (active, resolved, complete, issue, version, sampled) =
            self.ledger.lock().order_snapshot(true);
        let active = active
            .into_iter()
            .map(|(row, execution)| {
                let mut order = PyOrder::from(row);
                order.0.execution_id = execution;
                order
            })
            .collect();
        (active, views(resolved), complete, issue, version, sampled)
    }
    fn bind_replay(&self, capture: Option<&replay::Capture>) {
        self.ledger
            .set_replay(capture.map(|handle| handle.0.clone()))
    }
    fn accept_submission(
        &self,
        py: Python<'_>,
        symbol: &str,
        token: Option<u64>,
        order: &PyOrder,
    ) -> PyResult<()> {
        let sampled = observed(py, None)?;
        let (mut book, before) = self.ledger.begin_report();
        book.submitted(symbol, token, order.row.clone(), sampled)
            .map_err(error)?;
        if let Some(replay) = self.ledger.replay() {
            replay.capture_order(&book, &order.row.0, Some(order), "submitted");
        }
        self.ledger
            .finish_report(book, before)
            .map_err(crate::bindings::error::to_py)?;
        Ok(())
    }
    fn prepare_execution(&self, id: &str) -> PyResult<()> {
        self.ledger.lock().prepare_execution(id).map_err(error)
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
            crate::bindings::codec::payload(context.1.bind(py).as_any())?.to_string(),
        );
        let mut book = self.ledger.lock();
        book.remember_metadata(
            key.clone(),
            OrderMetadata {
                leg: None,
                execution_id,
                intent_id,
                parent_order_id,
                position_side,
                context,
            },
        );
        self.ledger
            .publish_trades(&mut book)
            .map_err(crate::bindings::error::to_py)?;
        Ok(book.terminal_order(&key).map(PyOrder::from))
    }
    fn historical_trade(&self, row: &PyTrade) -> PyResult<()> {
        let mut book = self.ledger.lock();
        book.historical_trade(row.row.clone(), None)
            .map_err(error)?;
        Ok(self
            .ledger
            .publish_trades(&mut book)
            .map_err(crate::bindings::error::to_py)?)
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
