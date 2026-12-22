//! 一轮算法共享 Rust 驱动和账本。只有策略协程和 Future 回调在 asyncio 线程运行。
use super::{algorithm_error, context::Leg, engine::PyCommand, PyTrade};
use crate::runtime::{
    execution::{
        driver::{Response, Run},
        planning::failure,
    },
    Result,
};
use axile_accounting::engine::{Command, Notice, Reply};
use pyo3::{exceptions::PyMemoryError, prelude::*, types::PyList};
use std::sync::Arc;

pub(super) struct ResolvedAlgorithm {
    pub function: Py<PyAny>,
    pub params: Py<PyAny>,
    pub option_exercise: bool,
}

impl Run {
    pub fn suspend<'py>(
        slf: &Bound<'py, Self>,
        ticket: u64,
        leg: u64,
    ) -> PyResult<Bound<'py, PyAny>> {
        let run = slf.get();
        let py = slf.py();
        let future = run
            .runner
            .get(py)
            .unwrap()
            .bind(py)
            .call_method1("suspend", (slf, leg, ticket))?;
        run.control.wake.notify_one();
        Ok(future)
    }
    fn close_leg(&self, py: Python<'_>, leg: u64) -> PyResult<()> {
        self.runner
            .get(py)
            .unwrap()
            .call_method1(py, "cancel_leg", (leg,))?;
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
}

fn failed(py: Python<'_>, error: PyErr) -> Response {
    if error.is_instance_of::<PyMemoryError>(py)
        || algorithm_error::truth(error.value(py), "requires_session_recovery")
    {
        return Response::Fatal(error.into());
    }
    match algorithm_error::failure(py, &error) {
        Ok(issue) => Response::Failed(error.into(), failure(issue)),
        Err(err) => Response::Fatal(err.into()),
    }
}

impl Run {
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
    pub(super) fn deliver(handle: &Py<Self>, notices: Vec<Notice>) -> Result<()> {
        Python::attach(|py| {
            let run = handle.bind(py).get();
            let batch = PyList::new(
                py,
                notices.into_iter().map(|n| {
                    let result = (n.status, n.handle, n.trade.map(PyTrade::from));
                    let error = n
                        .error
                        .map(|f| (f.code, f.message, f.blocked, f.retry_after));
                    (n.ticket, result, error)
                }),
            )?;
            run.runner
                .get(py)
                .unwrap()
                .call_method1(py, "deliver", (batch,))?;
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
