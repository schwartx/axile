//! 一轮算法共享 Rust 驱动和账本。只有策略协程和 Future 回调在 asyncio 线程运行。
use super::{
    commands, context::Leg, dispatch, engine::PyCommand, executor::PyExecutor, payload, output,
    Ledger, PyTrade,
};
use crate::runtime::{
    broker::Broker,
    ledger::assets::PyAssets,
    execution::{
        driver::{Response, Run as NativeRun},
        planning::failure,
    },
    Result,
};
use axile_accounting::engine::{Command, Notice, Reply, Summary};
use pyo3::{exceptions::PyMemoryError, prelude::*, types::PyDict};
use serde_json::Value;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

pub(super) struct Algorithm(Py<Run>);

#[pyclass(frozen)]
pub(super) struct Run {
    pub native: Arc<NativeRun>,
    pub owner: Py<PyAny>,
    pub book: Py<Ledger>,
    pub engine: Py<PyExecutor>,
    pub snapshot: Mutex<Py<PyAssets>>,
    pub strategies: Py<PyDict>,
    pub legs: Py<PyDict>,
    guard: Py<PyAny>,
    waiting: Mutex<HashMap<u64, (u64, Py<PyAny>)>>,
    runner: Py<PyAny>,
    event_loop: Py<PyAny>,
}

impl Run {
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
    fn withdraw(&self, ticket: u64, future: &Bound<'_, PyAny>) -> PyResult<()> {
        let holder = self.waiting.lock().unwrap().remove(&ticket);
        if let Some((leg, _)) = holder {
            if future.call_method0("cancelled")?.is_truthy()? {
                self.native.engine.driver.lock().unwrap()
                    .withdraw(&self.native.key, leg, ticket);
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

impl Algorithm {
    pub(super) fn start(broker: &Broker, native: Arc<NativeRun>, snapshot: Py<PyAssets>) -> Result<Arc<Self>> {
        Python::attach(|py| {
            let sdk = broker.plugin.bind(py);
            let book = sdk
                .getattr("ledger")?
                .cast_into::<Ledger>()
                .map_err(PyErr::from)?;
            let guard = sdk.getattr("risk")?.getattr("primary")?;
            let engine = Py::new(py, PyExecutor(native.engine.clone()))?;
            let runner = py
                .import("axile.algorithms.core.context")?
                .call_method0("_AlgorithmLoop")?;
            let run = Bound::new(
                py,
                Run {
                    owner: broker.plugin.clone_ref(py),
                    book: book.clone().unbind(),
                    engine,
                    snapshot: Mutex::new(snapshot),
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
            Ok(Arc::new(Self(run.unbind())))
        })
    }
    pub(super) fn launch(&self, command: Arc<Command>) -> Result<()> {
        Python::attach(|py| {
            let run = self.0.bind(py);
            run.get()
                .runner
                .call_method1(py, "launch", (run, PyCommand(command)))?;
            Ok(())
        })
    }
    pub(super) fn perform(&self, command: Arc<Command>) -> Response {
        Python::attach(|py| {
            let run = self.0.bind(py);
            let state = run.get();
            let perform = || {
                let cmd = Bound::new(py, PyCommand(command))?;
                let frozen = py
                    .import("axile.brokers.catalog_execution")?
                    .getattr("catalog_frozen")?;
                let futures = state
                    .owner
                    .bind(py)
                    .getattr("session_kind")?
                    .eq("cn_futures")?;
                let token = frozen.call_method1("set", (futures,))?;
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
                Ok(reply) => Response::Success(reply),
                Err(err) => failed(py, err),
            }
        })
    }
    pub(super) fn deliver(&self, notices: Vec<Notice>) -> Result<()> {
        Python::attach(|py| {
            let run = self.0.bind(py).get();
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
                    (&resolve, self.0.bind(py), n.ticket, result, error),
                )?;
            }
            Ok(())
        })
    }
    pub(super) fn close(&self) -> Result<()> {
        Python::attach(|py| {
            let run = self.0.bind(py).get();
            run.book.setattr(py, "on_change", py.None())?;
            run.runner.call_method0(py, "close")?;
            for leg in run.legs.bind(py).keys().extract::<Vec<u64>>()? {
                run.close_leg(py, leg)?;
            }
            Ok(())
        })
    }
    pub(super) fn output(&self, summary: Summary) -> Result<Value> {
        Python::attach(|py| {
            Ok(payload(&output::result(
                py,
                self.0.bind(py).get(),
                summary,
            )?)?)
        })
    }
}
