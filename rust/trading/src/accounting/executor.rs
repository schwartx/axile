//! 单轮执行只借用常驻账本与风控，渠道调用期间不占用它们。
use super::engine::{
    answer, failure, Answer, ErrorRow, Notification, PyCommand, PyOrderState, PyProgress,
};
use super::{
    assets::PyAssets,
    facts::PyTrade,
    ledger::{error, views, CommandError, PyLedger},
    risk::PyRisk,
};
use axile_accounting::engine::{self, Driver, Intent};
use axile_accounting::resident::Key;
use pyo3::{exceptions::PyRuntimeError, prelude::*, types::PyDict};
use std::collections::HashMap;
type Advance = (
    Vec<PyCommand>,
    Vec<Notification>,
    Option<f64>,
    bool,
    Option<u64>,
);

#[pyclass(name = "Executor", module = "axile.server._native._trading")]
pub(super) struct PyExecutor(pub(super) Driver, pub(super) Py<PyLedger>, Py<PyRisk>);
#[pymethods]
impl PyExecutor {
    #[pyo3(signature=(cmd,id,op,symbol,deadlines,ticket,order))]
    fn request_budget(
        &self,
        cmd: &PyCommand,
        id: &str,
        op: &str,
        symbol: Option<&str>,
        deadlines: Vec<f64>,
        ticket: Option<u64>,
        order: Option<&str>,
    ) -> PyResult<(Option<f64>, bool, Option<axile_accounting::control::Ticket>)> {
        let (limit, cleanup) = self
            .0
            .request_budget(&cmd.0, id, op, symbol, deadlines)
            .map_err(error)?;
        let key = ticket
            .map(|n| self.0.operation_key(id, n, order))
            .transpose()
            .map_err(error)?;
        Ok((limit, cleanup, key))
    }

    #[new]
    #[pyo3(signature=(book,risk,run,deadline,flags,parallel,request,control))]
    fn new(
        py: Python<'_>,
        book: Py<PyLedger>,
        risk: Py<PyRisk>,
        run: &str,
        deadline: Option<f64>,
        flags: (bool, bool),
        parallel: usize,
        request: &Bound<'_, PyAny>,
        control: String,
    ) -> PyResult<Self> {
        let input = super::request::start(request)?;
        let driver = Driver::start_engine(
            &mut book.try_borrow_mut(py)?.0,
            &risk.try_borrow(py)?.0,
            run,
            deadline,
            flags,
            parallel,
            input,
            control,
        )
        .map_err(error)?;
        Ok(Self(driver, book, risk))
    }
    fn discard_operation(&mut self, py: Python<'_>, ticket: u64, ms: i64) -> PyResult<Option<u64>> {
        Ok(self
            .0
            .discard_operation(&mut self.2.try_borrow_mut(py)?.0, ticket, ms))
    }
    fn release_queued(&mut self, py: Python<'_>) -> PyResult<()> {
        self.0.release_queued(&mut self.2.try_borrow_mut(py)?.0);
        Ok(())
    }
    fn advance(&mut self, py: Python<'_>, run: &str, now: f64, wall: i64) -> PyResult<Advance> {
        let batch = self
            .0
            .advance(
                &mut self.1.try_borrow_mut(py)?.0,
                &mut self.2.try_borrow_mut(py)?.0,
                run,
                now,
                wall,
            )
            .map_err(error)?;
        let commands = batch.commands.into_iter().map(PyCommand).collect();
        let notices = batch
            .completed
            .into_iter()
            .map(|n| {
                (
                    n.ticket,
                    n.status,
                    n.handle,
                    n.error
                        .map(|f| (f.code, f.message, f.blocked, f.retry_after)),
                    n.trade.map(PyTrade::from),
                )
            })
            .collect();
        Ok((
            commands,
            notices,
            batch.wake,
            batch.finished,
            self.2.try_borrow(py)?.0.quota.next(wall),
        ))
    }
    fn respond(
        &mut self,
        py: Python<'_>,
        run: &str,
        cmd: &PyCommand,
        reply: Answer,
        now: f64,
    ) -> PyResult<()> {
        self.0
            .respond(
                &mut self.1.try_borrow_mut(py)?.0,
                &mut self.2.try_borrow_mut(py)?.0,
                run,
                &cmd.0,
                answer(reply)?,
                now,
            )
            .map_err(error)
    }
    fn strategy_finished(&mut self, run: &str, leg: u64, issue: Option<ErrorRow>) -> PyResult<()> {
        self.0
            .strategy_finished(run, leg, issue.map(failure))
            .map_err(error)
    }
    fn stop_engine(&mut self, run: &str, cancel: bool) -> PyResult<()> {
        self.0.stop_engine(run, cancel).map_err(error)
    }
    fn check_command(
        &self,
        py: Python<'_>,
        run: &str,
        cmd: &PyCommand,
        now: f64,
        wall: i64,
        valuable: Option<bool>,
    ) -> PyResult<bool> {
        self.0
            .authorize_command(
                &self.1.try_borrow(py)?.0,
                &self.2.try_borrow(py)?.0,
                run,
                &cmd.0,
                now,
                wall,
                valuable,
            )
            .map_err(|e| CommandError::new_err((e.message, e.code, e.retry_after)))
    }
    fn engine_deadline(&self, run: &str) -> PyResult<Option<f64>> {
        self.0.engine_deadline(run).map_err(error)
    }
    #[pyo3(signature=(run, strategies, assets, inputs=None))]
    fn execution_symbols(
        slf: &Bound<'_, Self>,
        run: &str,
        strategies: &Bound<'_, PyDict>,
        assets: &Bound<'_, PyAny>,
        inputs: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<(&'static str, Py<PyDict>)> {
        let summary = {
            let engine = slf.try_borrow()?;
            let book = engine.1.try_borrow(slf.py())?;
            engine.0.engine_results(&book.0, run).map_err(error)?
        };
        let status = summary.status;
        let assets: Py<PyAssets> = if assets.is_callable() {
            if let Some(issue) = summary.refresh_error.as_deref().filter(|s| !s.is_empty()) {
                return Err(PyRuntimeError::new_err(issue.to_owned()));
            }
            assets.call0()?.extract()?
        } else {
            assets.extract()?
        };
        Ok((
            status,
            super::output::symbols(
                summary,
                strategies,
                &mut Default::default(),
                inputs,
                Some(&assets),
            )?,
        ))
    }
    #[allow(clippy::too_many_arguments)]
    fn stage_execution(
        slf: &Bound<'_, Self>,
        run: &str,
        request: &Bound<'_, PyDict>,
        inputs: &Bound<'_, PyAny>,
        strategies: &Bound<'_, PyDict>,
        references: &Bound<'_, PyDict>,
        assets: Py<PyAssets>,
        notification: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Py<PyAny>> {
        let summary = {
            let engine = slf.try_borrow()?;
            let book = engine.1.try_borrow(slf.py())?;
            engine.0.engine_results(&book.0, run).map_err(error)?
        };
        super::output::stage_summary(
            request,
            assets,
            summary,
            strategies,
            references.extract()?,
            inputs,
            notification,
        )
    }
    fn strategy_position(&self, py: Python<'_>, run: &str, leg: u64) -> PyResult<PyProgress> {
        self.0
            .strategy_position(&self.1.try_borrow(py)?.0, run, leg)
            .map(|row| PyProgress { row })
            .map_err(error)
    }
    fn strategy_volume(
        &mut self,
        run: &str,
        leg: u64,
        volume: Option<f64>,
        cumulative_at: Option<i64>,
    ) -> PyResult<Option<f64>> {
        self.0
            .strategy_volume(run, leg, volume, cumulative_at)
            .map_err(error)
    }
    fn strategy_orders(&self, py: Python<'_>, run: &str, leg: u64) -> PyResult<Vec<u64>> {
        self.0
            .strategy_orders(&self.1.try_borrow(py)?.0, run, leg)
            .map_err(error)
    }
    fn strategy_trades(
        &self,
        py: Python<'_>,
        run: &str,
        leg: u64,
        handle: Option<u64>,
    ) -> PyResult<Vec<PyTrade>> {
        self.0
            .strategy_trades(&self.1.try_borrow(py)?.0, run, leg, handle)
            .map(views)
            .map_err(error)
    }
    fn strategy_order(
        &self,
        py: Python<'_>,
        run: &str,
        leg: u64,
        handle: u64,
    ) -> PyResult<PyOrderState> {
        self.0
            .strategy_order(&self.1.try_borrow(py)?.0, run, leg, handle)
            .map(|row| PyOrderState { row })
            .map_err(error)
    }
    fn withdraw(&mut self, run: &str, leg: u64, ticket: u64) {
        self.0.withdraw(run, leg, ticket)
    }
    fn request_exercise(
        &mut self,
        py: Python<'_>,
        run: &str,
        leg: u64,
        request: (String, u64, bool, f64),
        deadline: f64,
    ) -> PyResult<u64> {
        let (action, qty, check, interval) = request;
        self.0
            .request(
                &mut self.1.try_borrow_mut(py)?.0,
                run,
                leg,
                Intent::Exercise(action, qty, check, interval),
                Some(deadline),
            )
            .map_err(error)
    }
}

use axile_accounting::execution::Positions;
use axile_accounting::sizing::Specification;
#[pyfunction]
pub(super) fn futures_scope(symbol: &str, products: Vec<(String, String)>) -> Option<String> {
    axile_accounting::engine::futures_scope(symbol, &products)
}
#[pyfunction]
pub(super) fn clear_targets(
    book: &PyLedger,
    include_frozen: bool,
) -> PyResult<(Positions, Positions)> {
    book.0.clear_targets(include_frozen).map_err(error)
}
#[pyfunction]
pub(super) fn stage_closed(
    book: &Bound<'_, PyLedger>,
    request: &Bound<'_, PyDict>,
    notification: Option<&Bound<'_, PyAny>>,
) -> PyResult<Py<PyAny>> {
    let closed = book.try_borrow()?.0.closed_session().map_err(error)?;
    super::output::stage_closed(book.py(), closed, request, notification)
}
// A portfolio preview is one read of the resident ledger. It cannot start or alter a plan.
#[pyfunction]
pub(super) fn preview_weights<'py>(
    book: &Bound<'py, PyLedger>,
    inputs: Vec<(String, f64, Specification)>,
) -> PyResult<Bound<'py, PyDict>> {
    let rows = {
        let ledger = book.try_borrow()?;
        let planning = ledger.0.planning(inputs.iter().map(|row| row.0.as_str()));
        inputs
            .iter()
            .map(|(symbol, weight, spec)| {
                planning
                    .preview(symbol, *weight, spec)
                    .map(|size| (symbol, size))
                    .map_err(error)
            })
            .collect::<PyResult<Vec<_>>>()?
    };
    let out = PyDict::new(book.py());
    for (symbol, size) in rows {
        out.set_item(
            symbol,
            super::engine::sizing_model(book.py(), symbol, &size)?,
        )?;
    }
    Ok(out)
}

#[pyclass(name = "OrderSweep", module = "axile.server._native._trading")]
pub(super) struct PySweep(engine::Sweep);

#[pymethods]
impl PySweep {
    #[new]
    fn new(book: &mut PyLedger) -> PyResult<Self> {
        engine::Sweep::begin(&mut book.0).map(Self).map_err(error)
    }
    fn advance(&mut self, book: &PyLedger, issue: Option<ErrorRow>) -> Option<PyCommand> {
        self.0.respond(issue.map(failure));
        self.0.next(&book.0, false).map(|action| {
            PyCommand(engine::Command {
                ticket: 0,
                symbol: String::new(),
                leg: 0,
                action,
            })
        })
    }

    fn finish(&self, book: &mut PyLedger) -> (HashMap<Key, f64>, Option<(bool, String)>) {
        let pending = self.0.pending(&book.0);
        (book.0.cancel_deltas(), pending)
    }
}
