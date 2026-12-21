//! 单账户运行时。账户循环串行切换任务，传输线程独立推进 HTTP/2 和额度确认。
mod bridge;
mod execution;
mod quota;
mod schedule;
mod server;
mod watch;

#[allow(dead_code)]
mod pb {
    include!(concat!(env!("OUT_DIR"), "/axile.account.v1.rs"));
}

use execution::{Command, Execution, Gate};
use pyo3::{
    class::{PyTraverseError, PyVisit},
    create_exception,
    exceptions::PyRuntimeError,
    prelude::*,
};
use std::collections::HashSet;

create_exception!(_core, Busy, PyRuntimeError);

#[pyclass(subclass)]
struct AccountRuntime {
    #[pyo3(get)]
    account_id: i64,
    instance: String,
    #[pyo3(get)]
    ledger: Py<PyAny>,
    #[pyo3(get)]
    schedule: Py<schedule::Schedule>,
    #[pyo3(get)]
    quota: quota::QuotaStream,
    gate: Gate,
    execution: Option<Execution>,
    #[pyo3(get)]
    terminating: Option<Py<PyAny>>,
    #[pyo3(get, set)]
    config_task: Option<Py<PyAny>>,
    #[pyo3(get)]
    closing: bool,
    #[pyo3(get)]
    retired: bool,
}

#[pymethods]
impl AccountRuntime {
    #[new]
    fn new(
        account_id: i64,
        instance: String,
        ledger: Py<PyAny>,
        schedule: Py<schedule::Schedule>,
    ) -> Self {
        Self {
            account_id,
            instance,
            ledger,
            schedule,
            quota: quota::QuotaStream::new(),
            gate: Gate::default(),
            execution: None,
            terminating: None,
            config_task: None,
            closing: false,
            retired: false,
        }
    }

    #[getter]
    fn task(&self) -> Option<&Py<PyAny>> {
        self.execution.as_ref().map(|e| &e.task)
    }

    #[getter]
    fn executor(&self) -> Option<&Py<PyAny>> {
        self.execution.as_ref()?.executor.as_ref()
    }

    #[pyo3(signature=(command_id, kind, trigger_source, supplement_step_id=None))]
    fn command(
        &self,
        command_id: String,
        kind: i32,
        trigger_source: String,
        supplement_step_id: Option<String>,
    ) -> PyResult<Command> {
        let request = pb::ExecuteRequest {
            command_id,
            kind,
            trigger_source,
            supplement_step_id,
            ..Default::default()
        };
        Command::new(request, false, self.account_id, &self.instance, &self.gate)
            .map_err(pyo3::exceptions::PyValueError::new_err)
    }

    fn reserve(&mut self, owner: Py<PyAny>, command: &mut Command, locked: bool) -> PyResult<bool> {
        let Some(permit) = command.permit.take() else {
            return Ok(false);
        };
        if self.closing
            || self.retired
            || self.terminating.is_some()
            || self.config_task.is_some()
            || locked
        {
            return Err(Busy::new_err("账户正在执行操作"));
        }
        self.execution = Some(Execution {
            task: owner,
            executor: None,
            _permit: permit,
        });
        Ok(true)
    }

    fn launch(&mut self, task: Py<PyAny>, executor: Py<PyAny>) -> PyResult<()> {
        let active = self
            .execution
            .as_mut()
            .ok_or_else(|| PyRuntimeError::new_err("执行尚未受理"))?;
        active.task = task;
        active.executor = Some(executor);
        Ok(())
    }

    fn release(&mut self, py: Python<'_>, owner: &Bound<'_, PyAny>) -> bool {
        if self.task().is_some_and(|task| task.bind(py).is(owner)) {
            self.execution = None;
            return true;
        }
        false
    }

    fn begin_termination(
        &mut self,
        py: Python<'_>,
        task: Py<PyAny>,
    ) -> PyResult<Option<Py<PyAny>>> {
        if self.terminating.is_some() {
            return Err(Busy::new_err("正在终止账户执行"));
        }
        self.terminating = Some(task);
        // 等待在途受理事务，不能等待正在执行的交易。
        Ok(self
            .execution
            .as_ref()
            .filter(|e| e.executor.is_none())
            .map(|e| e.task.clone_ref(py)))
    }

    fn end_termination(&mut self) {
        self.terminating = None;
    }

    fn retire_instance(&mut self) -> bool {
        !std::mem::replace(&mut self.retired, true)
    }

    fn shutdown(&mut self, locked: bool) -> PyResult<()> {
        if locked
            || self.execution.is_some()
            || self.config_task.is_some()
            || self.terminating.is_some()
        {
            return Err(Busy::new_err("账户正在执行操作"));
        }
        self.closing = true;
        Ok(())
    }

    fn begin_close(&mut self) {
        self.closing = true;
    }

    fn listen(
        &self,
        database: String,
        token: String,
        methods: HashSet<String>,
        socket: Option<String>,
    ) -> PyResult<server::Server> {
        server::start(self, database, token, methods, socket)
    }

    fn __traverse__(&self, visit: PyVisit<'_>) -> Result<(), PyTraverseError> {
        visit.call(&self.ledger)?;
        visit.call(&self.schedule)?;
        visit.call(&self.terminating)?;
        visit.call(&self.config_task)?;
        if let Some(active) = self.execution.as_ref() {
            visit.call(&active.task)?;
            visit.call(&active.executor)?;
        }
        Ok(())
    }
}

pub(crate) fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<AccountRuntime>()?;
    m.add_class::<schedule::Schedule>()?;
    m.add("Busy", m.py().get_type::<Busy>())
}
