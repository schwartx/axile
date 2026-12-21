//! 一轮算法共享 Rust 驱动和账本。只有策略协程和 Future 回调在 asyncio 线程运行。
use super::{
    commands, context::Leg, dispatch, engine::PyCommand, executor::PyExecutor, payload, planning,
    PyLedger, PyTrade,
};
use crate::runtime::{
    clock::Clock,
    execution::{
        driver::{AlgorithmHost, Response, Run as NativeRun},
        planning::{answer, failure},
    },
    Error, Result,
};
use axile_accounting::engine::{Command, Notice, Reply, Summary};
use pyo3::{exceptions::PyMemoryError, prelude::*, types::PyDict};
use serde_json::Value;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, OnceLock},
};

pub(super) struct Algorithm {
    sdk: Py<PyAny>,
    inputs: Py<PyDict>,
    run: OnceLock<Py<Run>>,
}

impl Algorithm {
    pub fn new(py: Python<'_>, sdk: Py<PyAny>) -> Self {
        Self {
            sdk,
            inputs: PyDict::new(py).unbind(),
            run: OnceLock::new(),
        }
    }
    fn run<'py>(&self, py: Python<'py>) -> &Bound<'py, Run> {
        self.run.get().unwrap().bind(py)
    }
}

#[pyclass(frozen)]
pub(super) struct Run {
    pub native: Arc<NativeRun>,
    pub key: String,
    pub owner: Py<PyAny>,
    pub book: Py<PyLedger>,
    pub engine: Py<PyExecutor>,
    pub clock: Arc<Clock>,
    pub inputs: Py<PyDict>,
    pub strategies: Py<PyDict>,
    pub legs: Py<PyDict>,
    guard: Py<PyAny>,
    waiting: Mutex<HashMap<u64, (u64, Py<PyAny>)>>,
    runner: Py<PyAny>,
    event_loop: Py<PyAny>,
}

impl Run {
    pub fn input<'py>(&self, py: Python<'py>, name: &str) -> PyResult<Bound<'py, PyAny>> {
        self.inputs.bind(py).as_any().get_item(name)
    }
    pub fn strategy<'py>(&self, py: Python<'py>, symbol: &str) -> PyResult<Bound<'py, PyAny>> {
        self.strategies.bind(py).as_any().get_item(symbol)
    }
    pub fn checkpoint(&self, _py: Python<'_>) -> PyResult<()> {
        Ok(self.native.checkpoint()?)
    }
    pub fn suspend<'py>(
        slf: &Bound<'py, Self>,
        ticket: u64,
        leg: u64,
    ) -> PyResult<Bound<'py, PyAny>> {
        let run = slf.get();
        let py = slf.py();
        let future = run.event_loop.bind(py).call_method0("create_future")?;
        run.waiting
            .lock()
            .unwrap()
            .insert(ticket, (leg, future.clone().unbind()));
        let callback = py
            .import("functools")?
            .call_method1("partial", (slf.getattr("withdraw")?, ticket))?;
        future.call_method1("add_done_callback", (callback,))?;
        run.native.control.wake.notify_one();
        Ok(future)
    }
    fn close_leg(&self, py: Python<'_>, leg: u64) -> PyResult<()> {
        let futures: Vec<_> = self
            .waiting
            .lock()
            .unwrap()
            .values()
            .filter(|(id, _)| *id == leg)
            .map(|(_, f)| f.clone_ref(py))
            .collect();
        for f in futures {
            f.call_method0(py, "cancel")?;
        }
        let ctx = self.legs.bind(py).call_method1("pop", (leg, py.None()))?;
        if !ctx.is_none() {
            Leg::close(ctx.cast::<Leg>()?)?;
        }
        Ok(())
    }
}

#[pymethods]
impl Run {
    fn take_future(&self, ticket: u64) -> Option<Py<PyAny>> {
        self.waiting
            .lock()
            .unwrap()
            .remove(&ticket)
            .map(|(_, future)| future)
    }
    fn withdraw(&self, py: Python<'_>, ticket: u64, future: &Bound<'_, PyAny>) -> PyResult<()> {
        let holder = self.waiting.lock().unwrap().remove(&ticket);
        if let Some((leg, _)) = holder {
            if future.call_method0("cancelled")?.is_truthy()? {
                self.engine
                    .try_borrow_mut(py)?
                    .withdraw(&self.key, leg, ticket);
                self.native.control.wake.notify_one();
            }
        }
        Ok(())
    }
    #[pyo3(signature=(_interrupted=false))]
    fn signal(&self, _interrupted: bool) {
        self.native.control.wake.notify_one();
    }
    fn finished(&self, cmd: &PyCommand, task: &Bound<'_, PyAny>) {
        let py = task.py();
        let response = match self.close_leg(py, cmd.0.leg) {
            Err(error) => Response::Fatal(error.into()),
            Ok(()) => match task.call_method0("result") {
                Ok(_) => Response::Success(Reply::default()),
                Err(error) => failed(py, error),
            },
        };
        self.native.complete(cmd.0.clone(), response);
    }
    fn authorize_exercise(&self, py: Python<'_>, cmd: &PyCommand) -> PyResult<()> {
        self.exercise(py, cmd)
    }
}

fn failed(py: Python<'_>, error: PyErr) -> Response {
    if error.is_instance_of::<PyMemoryError>(py)
        || commands::truth(error.value(py), "requires_session_recovery")
    {
        return Response::Fatal(error.into());
    }
    match commands::failure(py, &error) {
        Ok(issue) => Response::Failed(error.into(), failure(issue)),
        Err(err) => Response::Fatal(err.into()),
    }
}

impl AlgorithmHost for Algorithm {
    fn read_assets(&self, key: &str, positions: bool, quantity: bool) -> Result<Value> {
        Python::attach(|py| {
            let assets = self
                .sdk
                .bind(py)
                .call_method1("initial_assets", (key, positions, quantity))?;
            self.inputs.bind(py).set_item("snapshot", &assets)?;
            Ok(payload(&assets)?)
        })
    }
    fn max_parallel(&self) -> Result<Option<usize>> {
        Python::attach(|py| {
            Ok(self
                .sdk
                .bind(py)
                .getattr("plugin")?
                .getattr("max_parallel_symbols")?
                .extract()?)
        })
    }
    fn start(&self, native: Arc<NativeRun>) -> Result<()> {
        Python::attach(|py| {
            let inputs = self.inputs.bind(py);
            let context = PyDict::new(py);
            context.set_item("trigger_source", &native.inputs.trigger)?;
            context.set_item("account_id", native.inputs.account_id)?;
            context.set_item("execution_id", &native.key)?;
            inputs.set_item("context", context)?;
            let sdk = self.sdk.bind(py);
            let book = sdk
                .getattr("ledger")?
                .cast_into::<PyLedger>()
                .map_err(PyErr::from)?;
            let guard = sdk.getattr("risk")?.getattr("primary")?;
            let engine = Py::new(py, PyExecutor(native.engine.clone()))?;
            let runner = py
                .import("axile.algorithms.core.context")?
                .call_method0("_AlgorithmLoop")?;
            let run = Bound::new(
                py,
                Run {
                    key: native.key.clone(),
                    owner: self.sdk.clone_ref(py),
                    book: book.clone().unbind(),
                    engine,
                    clock: native.control.clock.clone(),
                    inputs: self.inputs.clone_ref(py),
                    strategies: PyDict::new(py).unbind(),
                    legs: PyDict::new(py).unbind(),
                    guard: guard.unbind(),
                    waiting: Mutex::default(),
                    event_loop: runner.getattr("loop")?.unbind(),
                    runner: runner.unbind(),
                    native,
                },
            )?;
            book.setattr("on_change", run.getattr("signal")?)?;
            let _ = self.run.set(run.unbind());
            Ok(())
        })
    }
    fn launch(&self, command: Arc<Command>) -> Result<()> {
        Python::attach(|py| {
            let run = self.run(py);
            run.get()
                .runner
                .call_method1(py, "launch", (run, PyCommand(command)))?;
            Ok(())
        })
    }
    fn perform(&self, command: Arc<Command>) -> Response {
        Python::attach(|py| {
            let run = self.run(py);
            let state = run.get();
            let perform = || {
                let cmd = Bound::new(py, PyCommand(command))?;
                let frozen = py
                    .import("axile.brokers.catalog_execution")?
                    .getattr("catalog_frozen")?;
                let token = frozen.call_method1(
                    "set",
                    (matches!(
                        state.native.session.identity.broker_type.as_str(),
                        "ctp" | "tq"
                    ),),
                )?;
                let result = dispatch::with_command(
                    state.guard.bind(py),
                    state.engine.bind(py).as_any(),
                    cmd.as_any(),
                    || commands::perform(run, &cmd),
                );
                frozen.call_method1("reset", (token,))?;
                result
            };
            match perform() {
                Ok(value) => match answer(value) {
                    Ok(reply) => Response::Success(reply),
                    Err(err) => Response::Fatal(Error::invalid(err)),
                },
                Err(err) => failed(py, err),
            }
        })
    }
    fn deliver(&self, notices: Vec<Notice>) -> Result<()> {
        Python::attach(|py| {
            let run = self.run(py).get();
            let resolve = py
                .import("axile.algorithms.core.context")?
                .getattr("_resolve")?;
            for n in notices {
                let result = (n.status, n.handle, n.trade.map(PyTrade::from));
                let error = n
                    .error
                    .map(|f| (f.code, f.message, f.blocked, f.retry_after));
                run.event_loop.call_method1(
                    py,
                    "call_soon_threadsafe",
                    (&resolve, self.run(py), n.ticket, result, error),
                )?;
            }
            Ok(())
        })
    }
    fn close(&self) -> Result<()> {
        Python::attach(|py| {
            let run = self.run(py).get();
            run.book.setattr(py, "on_change", py.None())?;
            run.runner.call_method0(py, "close")?;
            for leg in run.legs.bind(py).keys().extract::<Vec<u64>>()? {
                run.close_leg(py, leg)?;
            }
            Ok(())
        })
    }
    fn output(&self, summary: Summary) -> Result<Value> {
        Python::attach(|py| {
            Ok(payload(&planning::result(
                py,
                self.run(py).get(),
                summary,
            )?)?)
        })
    }
}
