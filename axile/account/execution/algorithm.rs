//! 一轮算法共享 Rust 驱动和账本。只有策略协程和 Future 回调在 asyncio 线程运行。
use super::{algorithm_error, engine::PyCommand, PyTrade};
use crate::runtime::{
    execution::driver::{Response, Run},
    Result,
};
use axile_accounting::engine::{Command, Notice, Reply};
use axile_storage::python::json_to_py;
use pyo3::{
    exceptions::{PyMemoryError, PyTypeError, PyValueError},
    prelude::*,
    types::PyList,
};
use serde_json::Value;
use std::sync::Arc;

pub(super) struct ResolvedAlgorithm {
    pub function: Py<PyAny>,
    pub params: Py<PyAny>,
    pub option_exercise: bool,
}

#[pyclass(frozen)]
pub(super) struct Callbacks(Arc<Run>);

impl std::ops::Deref for Callbacks {
    type Target = Run;
    fn deref(&self) -> &Run {
        &self.0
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
            .runner
            .get(py)
            .unwrap()
            .bind(py)
            .call_method1("suspend", (slf, leg, ticket))?;
        run.control.wake.notify_one();
        Ok(future)
    }
}

impl Run {
    // 重规划沿用本轮首次解析的配置。插件校验期间不持有锁。
    pub(super) fn resolve_algorithm(
        &self,
        config: &Value,
        name: &str,
        model: &str,
    ) -> PyResult<Arc<ResolvedAlgorithm>> {
        if let Some(algorithm) = self.algorithms.lock().unwrap().get(config) {
            return Ok(algorithm.clone());
        }
        let algorithm = Python::attach(|py| -> PyResult<_> {
            let model = py
                .import("axile.shared.order_param_model")?
                .getattr("OrderParamModel")?
                .call1((model,))?;
            let meta = py.import("axile.algorithms.core.base")?.call_method1(
                "resolve_algorithm_metadata",
                (name, &self.session.identity.broker_type, model),
            )?;
            let params = meta
                .call_method1("parse_params", (json_to_py(py, &config["params"])?,))
                .map_err(|err| {
                    if err.is_instance_of::<PyValueError>(py)
                        || err.is_instance_of::<PyTypeError>(py)
                    {
                        if let Ok(exc) = py.import("axile.shared.request").and_then(|m| {
                            m.call_method1(
                                "AlgorithmParamsError",
                                (format!("算法 '{name}' 的参数非法"),),
                            )
                        }) {
                            let error = PyErr::from_value(exc);
                            error.set_cause(py, Some(err));
                            return error;
                        }
                    }
                    err
                })?;
            Ok(Arc::new(ResolvedAlgorithm {
                function: meta.getattr("func")?.unbind(),
                params: params.unbind(),
                option_exercise: meta.getattr("option_exercise")?.extract()?,
            }))
        })?;
        self.algorithms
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
    fn withdraw(&self, leg: u64, ticket: u64) {
        self.engine.driver().withdraw(&self.key, leg, ticket);
        self.control.wake.notify_one();
    }
    fn finished(&self, cmd: &PyCommand, task: &Bound<'_, PyAny>) {
        let py = task.py();
        let response = match self.close_leg(py, cmd.command.leg) {
            Err(error) => Response::Fatal(error.into()),
            Ok(()) => match task.call_method0("result") {
                Ok(_) => Response::Success(Reply::default()),
                Err(error) => failed(py, error),
            },
        };
        self.complete(cmd.command.clone(), response);
    }
}

fn failed(py: Python<'_>, error: PyErr) -> Response {
    if error.is_instance_of::<PyMemoryError>(py)
        || algorithm_error::truth(error.value(py), "requires_session_recovery")
    {
        return Response::Fatal(error.into());
    }
    match algorithm_error::failure(py, &error) {
        Ok(issue) => Response::Failed(error.into(), issue),
        Err(err) => Response::Fatal(err.into()),
    }
}

impl Run {
    pub(super) fn launch(
        run: &Arc<Self>,
        command: Arc<Command>,
        feed: super::feed::SharedFeed,
    ) -> Result<()> {
        Python::attach(|py| {
            let runner = run.runner.get_or_try_init(py, || {
                py.import("axile.algorithms.core.context")?
                    .call_method0("_AlgorithmLoop")
                    .map(Bound::unbind)
            })?;
            runner.call_method1(
                py,
                "launch",
                (Callbacks(run.clone()), PyCommand { command, feed }),
            )?;
            Ok(())
        })
    }
    pub(super) fn deliver(run: &Arc<Self>, notices: Vec<Notice>) -> Result<()> {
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
