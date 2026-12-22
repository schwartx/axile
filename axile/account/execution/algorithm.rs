//! 一轮算法共享 Rust 驱动和账本。只有策略协程和 Future 回调在 asyncio 线程运行。
use super::{
    commands, context::Leg, dispatch, engine::PyCommand, executor::Executor, PyTrade,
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
use pyo3::{
    exceptions::PyMemoryError,
    prelude::*,
    types::{PyDict, PyList},
};
use std::sync::{Arc, Mutex};

pub(super) struct ResolvedAlgorithm {
    pub function: Py<PyAny>,
    pub params: Py<PyAny>,
    pub option_exercise: bool,
}

pub(super) struct AlgorithmState {
    pub name: String,
    pub memory: Py<PyDict>,
    pub initial: Option<Py<super::price::PyPrice>>,
    pub reference: Option<Py<super::price::PyPrice>>,
    pub conversion: Option<Box<axile_accounting::assets::Conversion>>,
    pub rejection: Option<axile_accounting::sizing::Sizing>,
    pub algorithm: Option<Arc<ResolvedAlgorithm>>,
    pub tick: Option<f64>,
    pub instrument: Option<(crate::pb::Instrument, Option<u64>)>,
}

impl Run {
    pub fn suspend<'py>(
        slf: &Bound<'py, Self>,
        ticket: u64,
        leg: u64,
    ) -> PyResult<Bound<'py, PyAny>> {
        let run = slf.get();
        let py = slf.py();
        let future = run.runner.get(py).unwrap().bind(py)
            .call_method1("suspend", (slf, leg, ticket))?;
        run.control.wake.notify_one();
        Ok(future)
    }
    fn close_leg(&self, py: Python<'_>, leg: u64) -> PyResult<()> {
        self.runner.get(py).unwrap().call_method1(py, "cancel_leg", (leg,))?;
        let ctx = self.legs.lock().unwrap().remove(&leg);
        if let Some(ctx) = ctx {
            Leg::close(ctx.bind(py))?;
        }
        Ok(())
    }
}

#[pymethods]
impl Run {
    fn withdraw(&self, leg: u64, ticket: u64) {
        self.engine.withdraw(&self.key, leg, ticket);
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
    fn authorize_exercise(&self, py: Python<'_>, cmd: &PyCommand, option: &Bound<'_, PyAny>) -> PyResult<()> {
        self.exercise(py, &cmd.0, option)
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
            let catalog = broker.catalog.get().unwrap().clone();
            let broker = broker.runtime.get().unwrap().bind(py);
            let run = Bound::new(
                py,
                Run {
                    catalog,
                    owner: broker.clone().unbind(),
                    engine: Arc::new(engine),
                    key: key.into(),
                    inputs,
                    session,
                    control,
                    completed: Default::default(),
                    snapshot: Mutex::new(snapshot),
                    algorithms: Mutex::default(),
                    rule_views: PyDict::new(py).unbind(),
                    strategies: Mutex::default(),
                    legs: Mutex::default(),
                    runner: pyo3::sync::PyOnceLock::new(),
                },
            )?;
            Ok(Arc::new(run.unbind()))
        })
    }
    pub(super) fn launch(handle: &Py<Self>, command: Arc<Command>) -> Result<()> {
        Python::attach(|py| {
            let run = handle.bind(py);
            let runner = run.get().runner.get_or_try_init(py, || {
                py.import("axile.algorithms.core.context")?
                    .call_method0("_AlgorithmLoop")
                    .map(Bound::unbind)
            })?;
            runner.call_method1(py, "launch", (run, PyCommand(command)))?;
            Ok(())
        })
    }
    pub(super) fn perform(handle: &Py<Self>, command: Arc<Command>) -> Response {
        Python::attach(|py| {
            let run = handle.bind(py);
            let state = run.get();
            let result = dispatch::with_command(
                &state.session.identity.instance_id,
                &state.engine,
                &command,
                || commands::perform(run, &command),
            );
            match result {
                Ok(reply) => Response::Success(reply),
                Err(err) => failed(py, err),
            }
        })
    }
    pub(super) fn deliver(handle: &Py<Self>, notices: Vec<Notice>) -> Result<()> {
        Python::attach(|py| {
            let run = handle.bind(py).get();
            let batch = PyList::new(
                py,
                notices.into_iter().map(|n| {
                    let result = (n.status, n.handle, n.trade.map(PyTrade::from));
                    let error = n.error.map(|f| (f.code, f.message, f.blocked, f.retry_after));
                    (n.ticket, result, error)
                }),
            )?;
            run.runner.get(py).unwrap().call_method1(py, "deliver", (batch,))?;
            Ok(())
        })
    }
    pub(super) fn close(&self) -> Result<()> {
        Python::attach(|py| {
            let Some(runner) = self.runner.get(py) else {
                return Ok(());
            };
            runner.call_method0(py, "close")?;
            let legs: Vec<_> = self.legs.lock().unwrap().keys().copied().collect();
            for leg in legs {
                self.close_leg(py, leg)?;
            }
            Ok(())
        })
    }
}
