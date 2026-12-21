//! 单轮执行只借用常驻账本与风控，交易接口调用期间不占用它们。
use super::engine::{PyOrderState, PyProgress};
use super::{
    facts::PyTrade,
    ledger::{error, views},
    Ledger,
};
use crate::runtime::quota::counters::{Permit, Shared};
use axile_accounting::engine::{self, Driver, Intent};
use axile_accounting::resident::LedgerResult;
use axile_accounting::sizing::Specification;
use pyo3::{prelude::*, types::PyDict};
use std::sync::Mutex;

pub(crate) struct Executor {
    driver: Mutex<Driver>,
    pub ledger: Ledger,
    pub(super) quotes: crate::runtime::quotes::Quotes,
    pub risk: Shared,
}

impl Executor {
    pub(super) fn driver(&self) -> std::sync::MutexGuard<'_, Driver> {
        self.driver.lock().unwrap()
    }

    pub(in crate::runtime) fn authorize_request(
        &self,
        cmd: &engine::Command,
        id: &str,
        op: &str,
        symbol: Option<&str>,
        ticket: Option<u64>,
        order: Option<&str>,
    ) -> LedgerResult<Permit> {
        self.driver().authorize_request(
            cmd,
            id,
            axile_storage::is_cleanup_operation(op),
            symbol,
            ticket,
            order,
        )
    }

    pub(super) fn authorize(
        &self,
        run: &str,
        cmd: &engine::Command,
        now: f64,
        wall: i64,
        valuable: Option<bool>,
    ) -> Result<bool, engine::Failure> {
        self.driver().authorize_command(
            &self.ledger.lock(),
            &self.risk.lock().unwrap().0,
            run,
            cmd,
            now,
            wall,
            valuable,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn start(
        account: &crate::runtime::Account,
        risk: Shared,
        run: &str,
        deadline: Option<f64>,
        flags: (bool, bool),
        parallel: usize,
        input: engine::Start,
        control: String,
    ) -> LedgerResult<Self> {
        let ledger = account.ledger.clone();
        let driver = Driver::start_engine(
            &mut ledger.lock(),
            &risk.lock().unwrap().0,
            run,
            deadline,
            flags,
            parallel,
            input,
            control,
        )?;
        Ok(Self {
            driver: Mutex::new(driver),
            quotes: account.quotes.lock().unwrap().clone(),
            ledger,
            risk,
        })
    }

    pub(super) fn strategy_position(&self, run: &str, leg: u64) -> PyResult<PyProgress> {
        self.driver()
            .strategy_position(&self.ledger.lock(), run, leg)
            .map(|row| PyProgress { row })
            .map_err(error)
    }
    pub(super) fn strategy_volume(
        &self,
        run: &str,
        leg: u64,
        volume: Option<f64>,
        cumulative_at: Option<i64>,
    ) -> PyResult<Option<f64>> {
        self.driver()
            .strategy_volume(run, leg, volume, cumulative_at)
            .map_err(error)
    }
    pub(super) fn strategy_orders(&self, run: &str, leg: u64) -> PyResult<Vec<u64>> {
        self.driver()
            .strategy_orders(&self.ledger.lock(), run, leg)
            .map_err(error)
    }
    pub(super) fn strategy_trades(
        &self,
        run: &str,
        leg: u64,
        handle: Option<u64>,
    ) -> PyResult<Vec<PyTrade>> {
        self.driver()
            .strategy_trades(&self.ledger.lock(), run, leg, handle)
            .map(views)
            .map_err(error)
    }
    pub(super) fn strategy_order(
        &self,
        run: &str,
        leg: u64,
        handle: u64,
    ) -> PyResult<PyOrderState> {
        self.driver()
            .strategy_order(&self.ledger.lock(), run, leg, handle)
            .map(|row| PyOrderState { row })
            .map_err(error)
    }
    pub(super) fn withdraw(&self, run: &str, leg: u64, ticket: u64) {
        self.driver().withdraw(run, leg, ticket)
    }
    pub(super) fn request_exercise(
        &self,
        run: &str,
        leg: u64,
        request: (String, u64, bool, f64),
        deadline: f64,
    ) -> PyResult<u64> {
        let (action, qty, check, interval) = request;
        self.driver()
            .request(
                &mut self.ledger.lock(),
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
// A portfolio preview is one read of the resident ledger. It cannot start or alter a plan.
#[pyfunction]
pub(super) fn preview_weights<'py>(
    book: &Bound<'py, Ledger>,
    inputs: Vec<(String, f64, Specification)>,
) -> PyResult<Bound<'py, PyDict>> {
    let names = inputs.iter().map(|(s, ..)| s.clone()).collect();
    weight_decisions(book, inputs, names)
}

pub(super) fn weight_decisions<'py>(
    book: &Bound<'py, Ledger>,
    inputs: Vec<(String, f64, Specification)>,
    names: Vec<String>,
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
                    .map_err(error)
            })
            .collect::<PyResult<Vec<_>>>()?
    };
    let out = PyDict::new(book.py());
    for (symbol, size) in names.iter().zip(rows) {
        out.set_item(
            symbol,
            super::output::TargetSizingDecision::from_sizing(book.py(), symbol, size)?,
        )?;
    }
    Ok(out)
}
