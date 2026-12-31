//! 一轮算法共享 Rust 驱动和账本。只有策略协程和 Future 回调在 asyncio 线程运行。
use super::{algorithm_error, Algorithms, Leg, PyTrade};
use crate::bindings::error::from_py;
use crate::bindings::{
    execution::driver::{Response, Run},
    Result,
};
use axile_accounting::engine::{Notice, Reply};
use axile_storage::python::json_to_py;
use pyo3::{exceptions::PyMemoryError, prelude::*, types::PyList};
use serde_json::Value;
use std::sync::Arc;

pub(in crate::bindings::execution) struct ResolvedAlgorithm {
    pub function: Py<PyAny>,
    pub params: Py<PyAny>,
    pub option_exercise: bool,
}

#[pyclass(frozen)]
pub(super) struct Callbacks(pub(super) Leg, pub(super) Arc<Algorithms>);

impl std::ops::Deref for Callbacks {
    type Target = Run;
    fn deref(&self) -> &Run {
        &self.0.run
    }
}

impl Callbacks {
    pub fn suspend<'py>(
        slf: &Bound<'py, Self>,
        ticket: u64,
        leg: u64,
    ) -> PyResult<Bound<'py, PyAny>> {
        let run = slf.get();
        let py = slf.py();
        let future = run
            .1
            .runner
            .get(py)
            .unwrap()
            .bind(py)
            .call_method1("suspend", (slf, leg, ticket))?;
        run.control.wake.notify_one();
        Ok(future)
    }
}

impl Algorithms {
    fn resolve(
        &self,
        py: Python<'_>,
        config: &Value,
        broker: &str,
        model: &str,
    ) -> PyResult<Arc<ResolvedAlgorithm>> {
        if let Some(algorithm) = self.cache.lock().unwrap().get(config) {
            return Ok(algorithm.clone());
        }
        let (function, params, option_exercise) = self
            .factory
            .call_method1(py, "resolve", (json_to_py(py, config)?, broker, model))?
            .extract(py)?;
        let algorithm = Arc::new(ResolvedAlgorithm {
            function,
            params,
            option_exercise,
        });
        self.cache
            .lock()
            .unwrap()
            .insert(config.clone(), algorithm.clone());
        Ok(algorithm)
    }

    fn close_leg(&self, py: Python<'_>, leg: u64) -> PyResult<()> {
        self.runner
            .get(py)
            .unwrap()
            .call_method1(py, "cancel_leg", (leg,))?;
        let ctx = self.legs.lock().unwrap().remove(&leg);
        if let Some(ctx) = ctx {
            ctx.get().close();
        }
        Ok(())
    }
}

#[pymethods]
impl Callbacks {
    #[getter]
    fn direct(&self) -> bool {
        self.0.direct()
    }
    #[getter]
    fn instance_id(&self) -> u64 {
        self.0.command.leg
    }
    fn withdraw(&self, leg: u64, ticket: u64) {
        if leg != self.0.command.leg {
            return;
        }
        self.0.api.withdraw(&mut self.engine.driver(), ticket);
        self.control.wake.notify_one();
    }
    fn finished(&self, task: &Bound<'_, PyAny>) {
        let py = task.py();
        let response = match self.1.close_leg(py, self.0.command.leg) {
            Err(error) => Response::Fatal(from_py(error)),
            Ok(()) => match task.call_method0("result") {
                Ok(_) => Response::Success(Reply::default()),
                Err(error) => failed(py, error),
            },
        };
        self.complete(self.0.command.clone(), response);
    }
}

fn failed(py: Python<'_>, error: PyErr) -> Response {
    if error.is_instance_of::<PyMemoryError>(py)
        || algorithm_error::truth(error.value(py), "requires_session_recovery")
    {
        return Response::Fatal(from_py(error));
    }
    match algorithm_error::failure(py, &error) {
        Ok(issue) => Response::Failed(from_py(error), issue),
        Err(err) => Response::Fatal(from_py(err)),
    }
}

impl axile_core::runtime::execution::driver::Algorithms for Algorithms {
    fn prepare(&self, symbol: &str, config: &Value, broker: &str, model: &str) -> Result<bool> {
        Python::attach(|py| -> PyResult<_> {
            let algorithm = self.resolve(py, config, broker, model)?;
            let option = algorithm.option_exercise;
            self.plans
                .lock()
                .unwrap()
                .entry(symbol.to_owned())
                .and_modify(|plan| plan.0 = algorithm.clone())
                .or_insert_with(|| (algorithm, pyo3::types::PyDict::new(py).unbind()));
            Ok(option)
        })
        .map_err(from_py)
    }

    fn memory(&self, symbol: &str) -> Result<Value> {
        Python::attach(|py| {
            let Some(memory) = self
                .plans
                .lock()
                .unwrap()
                .get(symbol)
                .map(|(_, m)| m.clone_ref(py))
            else {
                return Ok(serde_json::json!({}));
            };
            let data = self.factory.call_method1(py, "serialize", (memory,))?;
            crate::bindings::codec::payload(data.bind(py))
        })
        .map_err(from_py)
    }

    fn launch(self: Arc<Self>, leg: Leg) -> Result<()> {
        Python::attach(|py| {
            let runner = self
                .runner
                .get_or_try_init(py, || self.factory.call0(py))?
                .clone_ref(py);
            runner.call_method1(py, "launch", (Callbacks(leg, self),))?;
            Ok(())
        })
        .map_err(from_py)
    }

    fn interrupt(&self, leg: u64) -> Result<()> {
        Python::attach(|py| {
            if let Some(runner) = self.runner.get(py) {
                runner.call_method1(py, "interrupt", (leg,))?;
            }
            Ok(())
        })
        .map_err(from_py)
    }

    fn deliver(&self, notices: Vec<Notice>) -> Result<()> {
        Python::attach(|py| {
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
            self.runner
                .get(py)
                .unwrap()
                .call_method1(py, "deliver", (batch,))?;
            Ok(())
        })
        .map_err(from_py)
    }
    fn close(&self) -> Result<()> {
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
        .map_err(from_py)
    }
}
