//! 单轮执行只借用常驻账本与风控，交易接口调用期间不占用它们。
use super::engine::{Notification, PyCommand, PyOrderState, PyProgress};
use super::planning::{failure, ErrorRow, PlanRow, build_plan};
use super::{
    assets::PyAssets,
    facts::PyTrade,
    ledger::{command_error, error, views},
    risk::PyRisk,
    Ledger,
};
use crate::runtime::quota::counters::Shared;
use axile_accounting::resident::LedgerResult;
use axile_accounting::engine::{self, Driver, Intent};
use axile_accounting::resident::Key;
use axile_accounting::execution::Positions;
use axile_accounting::sizing::Specification;
use pyo3::{exceptions::PyRuntimeError, prelude::*, types::PyDict};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};
pub(crate) struct Executor {
    pub driver:Mutex<Driver>,
    pub ledger:Ledger,
    pub risk:Shared,
}

impl Executor {
    pub(super) fn authorize(&self, run:&str, cmd:&engine::Command, now:f64, wall:i64, valuable:Option<bool>) -> Result<bool,engine::Failure> {
        self.driver.lock().unwrap().authorize_command(&self.ledger.lock(), &self.risk.lock().unwrap().0, run, cmd, now, wall, valuable)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn start(ledger: Ledger, risk: Shared, run:&str, deadline:Option<f64>, flags:(bool,bool), parallel:usize, input:engine::Start, control:String)->LedgerResult<Arc<Self>> {
        let driver = Driver::start_engine(
            &mut ledger.lock(),
            &risk.lock().unwrap().0,
            run,
            deadline,
            flags,
            parallel,
            input,
            control,
        )
        ?;
        Ok(Arc::new(Self {
            driver: Mutex::new(driver),
            ledger,
            risk,
        }))
    }
}

type Answer = (
    Option<ErrorRow>,
    Option<String>,
    Option<Vec<PlanRow>>,
    Vec<engine::PricingIssue>,
    Option<String>,
);
fn answer((issue, id, plans, rejections, exercise_status): Answer) -> Result<engine::Reply,String> {
    Ok(engine::Reply {
        failure: issue.map(failure),
        id,
        plans: plans
            .map(|p| p.into_iter().map(build_plan).collect::<Result<_,_>>())
            .transpose()?,
        rejections: rejections
            .into_iter()
            .map(engine::pricing_rejection)
            .collect(),
        exercise_status,
    })
}

pub(super) type Advance = (
    Vec<PyCommand>,
    Vec<Notification>,
    Option<f64>,
    bool,
    Option<u64>,
);

#[pyclass(name = "Executor", module = "axile.shared._native._trading")]
pub(super) struct PyExecutor(pub(super) Arc<Executor>);
impl PyExecutor {
    pub(super) fn driver(&self) -> std::sync::MutexGuard<'_, Driver> {
        self.0.driver.lock().unwrap()
    }
}
#[pymethods]
impl PyExecutor {
    #[new]
    #[pyo3(signature=(book,risk,run,deadline,flags,parallel,request,control))]
    pub(super) fn new(
        py: Python<'_>,
        book: Py<Ledger>,
        risk: Py<PyRisk>,
        run: &str,
        deadline: Option<f64>,
        flags: (bool, bool),
        parallel: usize,
        request: &Bound<'_, PyAny>,
        control: String,
    ) -> PyResult<Self> {
        let input = super::request::start(request)?;
        let ledger = book.try_borrow(py)?.clone();
        let risk = risk.try_borrow(py)?.0.clone();
        Executor::start(ledger, risk, run, deadline, flags, parallel, input, control)
            .map(Self).map_err(error)
    }
    pub(super) fn discard_operation(
        &mut self,
        _py: Python<'_>,
        ticket: u64,
        ms: i64,
    ) -> PyResult<Option<u64>> {
        Ok(self
            .driver()
            .discard_operation(&mut self.0.risk.lock().unwrap().0, ticket, ms))
    }
    pub(super) fn release_queued(&mut self, _py: Python<'_>) -> PyResult<()> {
        self.driver()
            .release_queued(&mut self.0.risk.lock().unwrap().0);
        Ok(())
    }
    pub(super) fn advance(
        &mut self,
        _py: Python<'_>,
        run: &str,
        now: f64,
        wall: i64,
    ) -> PyResult<Advance> {
        let batch = self
            .driver()
            .advance(
                &mut self.0.ledger.lock(),
                &mut self.0.risk.lock().unwrap().0,
                run,
                now,
                wall,
            )
            .map_err(error)?;
        let commands = batch
            .commands
            .into_iter()
            .map(|c| PyCommand(Arc::new(c)))
            .collect();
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
            self.0.risk.lock().unwrap().0.quota.next(wall),
        ))
    }
    pub(super) fn respond(
        &mut self,
        _py: Python<'_>,
        run: &str,
        cmd: &PyCommand,
        reply: Answer,
        now: f64,
    ) -> PyResult<()> {
        self.driver()
            .respond(
                &mut self.0.ledger.lock(),
                &mut self.0.risk.lock().unwrap().0,
                run,
                &cmd.0,
                answer(reply).map_err(pyo3::exceptions::PyValueError::new_err)?,
                now,
            )
            .map_err(error)
    }
    pub(super) fn strategy_finished(
        &mut self,
        run: &str,
        leg: u64,
        issue: Option<ErrorRow>,
    ) -> PyResult<()> {
        self.driver()
            .strategy_finished(run, leg, issue.map(failure))
            .map_err(error)
    }
    pub(super) fn stop_engine(&mut self, run: &str, cancel: bool) -> PyResult<()> {
        self.driver().stop_engine(run, cancel).map_err(error)
    }
    pub(super) fn check_command(
        &self,
        _py: Python<'_>,
        run: &str,
        cmd: &PyCommand,
        now: f64,
        wall: i64,
        valuable: Option<bool>,
    ) -> PyResult<bool> {
        self.0.authorize(run, &cmd.0, now, wall, valuable).map_err(command_error)
    }
    fn authorize_request(
        &self,
        cmd: &PyCommand,
        id: &str,
        op: &str,
        symbol: Option<&str>,
        command: Option<u64>,
        order: Option<&str>,
    ) -> PyResult<(Option<f64>, bool, Option<axile_accounting::control::Ticket>)> {
        self.driver()
            .authorize_request(
                &cmd.0,
                id,
                axile_storage::is_cleanup_operation(op),
                symbol,
                command,
                order,
            )
            .map_err(error)
    }
    pub(super) fn execution_result(
        slf: &Bound<'_, Self>,
        run: &str,
        assets: &Bound<'_, PyAny>,
    ) -> PyResult<Py<PyDict>> {
        let summary = {
            let engine = slf.try_borrow()?;
            let summary = engine
                .driver()
                .engine_results(&engine.0.ledger.lock(), run)
                .map_err(error)?;
            summary
        };
        let assets: Py<PyAssets> = if assets.is_callable() {
            if let Some(issue) = summary.refresh_error.as_deref().filter(|s| !s.is_empty()) {
                return Err(PyRuntimeError::new_err(issue.to_owned()));
            }
            assets.call0()?.extract()?
        } else {
            assets.extract()?
        };
        super::output::execution_result(slf.py(), summary, assets)
    }
    pub(super) fn strategy_position(
        &self,
        _py: Python<'_>,
        run: &str,
        leg: u64,
    ) -> PyResult<PyProgress> {
        self.driver()
            .strategy_position(&self.0.ledger.lock(), run, leg)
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
        self.driver()
            .strategy_volume(run, leg, volume, cumulative_at)
            .map_err(error)
    }
    pub(super) fn strategy_orders(
        &self,
        _py: Python<'_>,
        run: &str,
        leg: u64,
    ) -> PyResult<Vec<u64>> {
        self.driver()
            .strategy_orders(&self.0.ledger.lock(), run, leg)
            .map_err(error)
    }
    pub(super) fn strategy_trades(
        &self,
        _py: Python<'_>,
        run: &str,
        leg: u64,
        handle: Option<u64>,
    ) -> PyResult<Vec<PyTrade>> {
        self.driver()
            .strategy_trades(&self.0.ledger.lock(), run, leg, handle)
            .map(views)
            .map_err(error)
    }
    pub(super) fn strategy_order(
        &self,
        _py: Python<'_>,
        run: &str,
        leg: u64,
        handle: u64,
    ) -> PyResult<PyOrderState> {
        self.driver()
            .strategy_order(&self.0.ledger.lock(), run, leg, handle)
            .map(|row| PyOrderState { row })
            .map_err(error)
    }
    pub(super) fn withdraw(&mut self, run: &str, leg: u64, ticket: u64) {
        self.driver().withdraw(run, leg, ticket)
    }
    pub(super) fn request_exercise(
        &mut self,
        _py: Python<'_>,
        run: &str,
        leg: u64,
        request: (String, u64, bool, f64),
        deadline: f64,
    ) -> PyResult<u64> {
        let (action, qty, check, interval) = request;
        self.driver()
            .request(
                &mut self.0.ledger.lock(),
                run,
                leg,
                Intent::Exercise(action, qty, check, interval),
                Some(deadline),
            )
            .map_err(error)
    }
}


#[pyfunction]
pub(super) fn futures_scope(symbol: &str) -> Option<String> {
    axile_accounting::engine::futures_scope(symbol)
}
#[pyfunction]
pub(super) fn clear_targets(
    book: &Ledger,
    include_frozen: bool,
) -> PyResult<(Positions, Positions)> {
    book.lock().clear_targets(include_frozen).map_err(error)
}
#[pyfunction]
pub(super) fn closed_result(book: &Bound<'_, Ledger>) -> PyResult<Py<PyDict>> {
    let closed = book.try_borrow()?.lock().closed_session();
    super::output::closed_result(book.py(), closed)
}
// A portfolio preview is one read of the resident ledger. It cannot start or alter a plan.
#[pyfunction]
pub(super) fn preview_weights<'py>(
    book: &Bound<'py, Ledger>,
    inputs: Vec<(String, f64, Specification)>,
) -> PyResult<Bound<'py, PyDict>> {
    let rows = {
        let ledger = book.try_borrow()?;
        let book = ledger.lock();
        let planning = book.planning(inputs.iter().map(|row| row.0.as_str()));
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

#[pyclass(name = "OrderSweep", module = "axile.shared._native._trading")]
pub(super) struct PySweep(engine::Sweep);

#[pymethods]
impl PySweep {
    #[new]
    pub(super) fn new(book: &mut Ledger) -> PyResult<Self> {
        engine::Sweep::begin(&mut book.lock())
            .map(Self)
            .map_err(error)
    }
    pub(super) fn advance(&mut self, book: &Ledger, issue: Option<ErrorRow>) -> Option<PyCommand> {
        self.0.respond(issue.map(failure));
        self.0.next(&book.lock(), false).map(|action| {
            PyCommand(Arc::new(engine::Command {
                ticket: 0,
                symbol: String::new(),
                leg: 0,
                action,
            }))
        })
    }

    pub(super) fn finish(&self, book: &mut Ledger) -> (HashMap<Key, f64>, Option<(bool, String)>) {
        let pending = self.0.pending(&book.lock());
        (book.lock().cancel_deltas(), pending)
    }
}
