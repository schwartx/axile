//! 一轮算法共享 Rust 驱动和账本。只有策略协程和 Future 回调在 asyncio 线程运行。
use super::{
    commands, context::Leg, dispatch, engine::PyCommand, executor::Executor, Ledger, PyTrade,
};
use crate::runtime::{
    broker::Broker,
    execution::{
        driver::{Response, Run},
        planning::failure,
        planning::Inputs,
        Control,
    },
    ledger::assets::PyAssets,
    quota::session::Session,
    Result,
};
use axile_accounting::engine::{Command, Notice, Reply};
use pyo3::{exceptions::PyMemoryError, prelude::*, types::PyDict};
use std::sync::{Arc, Mutex};

pub(super) struct AlgorithmState {
    pub name: String,
    pub memory: Py<PyDict>,
    pub initial: Option<Py<super::price::PyPrice>>,
    pub reference: Option<Py<super::price::PyPrice>>,
    pub conversion: Option<Py<PyAny>>,
    pub rejection: Option<Py<PyAny>>,
    pub function: Option<Py<PyAny>>,
    pub params: Py<PyAny>,
    pub rules: Py<PyAny>,
    pub tick: Option<f64>,
}

impl Run {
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
        run.control.wake.notify_one();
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
        let ctx = self.legs.lock().unwrap().remove(&leg);
        if let Some(ctx) = ctx {
            Leg::close(ctx.bind(py))?;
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
                self.engine.withdraw(&self.key, leg, ticket);
                self.control.wake.notify_one();
            }
        }
        Ok(())
    }
    #[pyo3(signature=(_interrupted=false))]
    fn signal(&self, _interrupted: bool) {
        self.control.wake.notify_one();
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
        self.complete(cmd.0.clone(), response);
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

impl Run {
    pub(super) fn start(
        broker: &Broker,
        key: &str,
        engine: Executor,
        inputs: Inputs,
        session: Session,
        control: Arc<Control>,
        snapshot: Py<PyAssets>,
    ) -> Result<Arc<Py<Self>>> {
        Python::attach(|py| {
            let broker = broker.runtime.get().unwrap().bind(py);
            let book = broker
                .getattr("ledger")?
                .cast_into::<Ledger>()
                .map_err(PyErr::from)?;
            let runner = py
                .import("axile.algorithms.core.context")?
                .call_method0("_AlgorithmLoop")?;
            let run = Bound::new(
                py,
                Run {
                    owner: broker.clone().unbind(),
                    book: book.clone().unbind(),
                    engine: Arc::new(engine),
                    key: key.into(),
                    inputs,
                    session,
                    control,
                    completed: Default::default(),
                    snapshot: Mutex::new(snapshot),
                    strategies: Mutex::default(),
                    legs: Mutex::default(),
                    waiting: Mutex::default(),
                    event_loop: runner.getattr("loop")?.unbind(),
                    runner: runner.unbind(),
                },
            )?;
            book.setattr("on_change", run.getattr("signal")?)?;
            Ok(Arc::new(run.unbind()))
        })
    }
    pub(super) fn launch(handle: &Py<Self>, command: Arc<Command>) -> Result<()> {
        Python::attach(|py| {
            let run = handle.bind(py);
            run.get()
                .runner
                .call_method1(py, "launch", (run, PyCommand(command)))?;
            Ok(())
        })
    }
    pub(super) fn perform(handle: &Py<Self>, command: Arc<Command>) -> Response {
        Python::attach(|py| {
            let run = handle.bind(py);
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
                    &state.session.identity.instance_id,
                    &state.engine,
                    &cmd.get().0,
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
    pub(super) fn deliver(handle: &Py<Self>, notices: Vec<Notice>) -> Result<()> {
        Python::attach(|py| {
            let run = handle.bind(py).get();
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
                    (&resolve, handle.bind(py), n.ticket, result, error),
                )?;
            }
            Ok(())
        })
    }
    pub(super) fn close(&self) -> Result<()> {
        Python::attach(|py| {
            self.book.setattr(py, "on_change", py.None())?;
            self.runner.call_method0(py, "close")?;
            let legs: Vec<_> = self.legs.lock().unwrap().keys().copied().collect();
            for leg in legs {
                self.close_leg(py, leg)?;
            }
            Ok(())
        })
    }
}
