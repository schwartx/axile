//! 执行循环和命令所有权留在 Rust。asyncio 仅在等待 Python 策略或 SDK 时运行。
use super::{
    engine::{Answer, PyCommand},
    executor::PyExecutor,
};
use pyo3::{
    exceptions::{PyMemoryError, PyRuntimeError},
    prelude::*,
    types::{PyDict, PyList},
};

#[pyfunction]
#[pyo3(signature=(pump,control,perform,make_feed,logger,deadline,allow_resting,parallel))]
pub(crate) fn drive(
    pump: &Bound<'_, PyAny>,
    control: &Bound<'_, PyAny>,
    perform: &Bound<'_, PyAny>,
    make_feed: &Bound<'_, PyAny>,
    logger: &Bound<'_, PyAny>,
    deadline: Option<f64>,
    allow_resting: bool,
    parallel: usize,
) -> PyResult<()> {
    let py = pump.py();
    if control.is_none() {
        return Err(PyRuntimeError::new_err("交易执行必须绑定账户额度会话"));
    }
    let run: String = pump.getattr("execution_id")?.extract()?;
    let book = pump.getattr("book")?;
    let risk = control.getattr("risk")?;
    let request = pump.getattr(if pump.getattr("virtual")?.is_truthy()? {
        "target"
    } else {
        "prepared"
    })?;
    let engine = Bound::new(
        py,
        PyExecutor::new(
            py,
            book.extract()?,
            risk.extract()?,
            &run,
            deadline,
            (control.getattr("broker_type")?.eq("ctp")?, allow_resting),
            parallel,
            &request,
            control.getattr("instance_id")?.extract()?,
        )?,
    )?;
    pump.setattr("control", control)?;
    pump.setattr("engine", &engine)?;
    let scope = py
        .import("axile.executor.quota")?
        .call_method1("account_control_scope", (control,))?;
    let runner = py.import("asyncio")?.call_method0("Runner")?;
    let loop_ = runner.call_method0("get_loop")?;
    let clock = pump.getattr("clock")?;
    let tasks = pump.getattr("_tasks")?.cast_into::<PyDict>()?;
    let completed = pump.getattr("_completed")?.cast_into::<PyList>()?;
    let controller = pump.getattr("controller")?;
    let cancel = controller.getattr("cancel_event").ok();
    let event = pump.getattr("_event")?;
    let done = pump.getattr("_finished")?;
    let signal = pump.getattr("signal")?;
    let native = crate::runtime::clock::installed();
    let mut driver = Driver {
        pump,
        engine: &engine,
        run: &run,
        clock: &clock,
        book: &book,
        native: native.as_deref(),
    };
    scope.call_method0("__enter__")?;
    let result = (|| -> PyResult<()> {
        pump.setattr(
            "_thread",
            py.import("threading")?.call_method0("get_ident")?,
        )?;
        pump.setattr("_loop", &loop_)?;
        book.setattr("on_change", pump.getattr("_changed")?)?;
        risk.setattr("on_change", &signal)?;
        if let Some(cancel) = &cancel {
            cancel.setattr("notify", &signal)?;
        }
        loop {
            event.call_method0("clear")?;
            for task in completed.iter() {
                let cmd = tasks
                    .call_method1("pop", (&task,))?
                    .cast_into::<PyCommand>()?;
                if !task.call_method0("cancelled")?.is_truthy()? {
                    driver.respond(cmd.get(), task.call_method0("result"))?;
                }
            }
            completed.call_method0("clear")?;
            if !book.getattr("execution")?.eq(&run)? {
                pump.call_method0("checkpoint")?;
                return Err(PyRuntimeError::new_err("执行账本已切换"));
            }
            let mode = pump.call_method0("get_termination_mode")?;
            if !mode.is_none() {
                engine
                    .try_borrow_mut()?
                    .stop_engine(&run, mode.eq("cancel_pending")?)?;
                pump.call_method0("_wake_calls")?;
            }
            let mono = driver.monotonic()?;
            let wall = if let Some(clock) = &native {
                clock.ms()
            } else {
                (clock.call_method0("time")?.extract::<f64>()? * 1000.) as i64
            };
            let (commands, notices, wake, finished, ticket) =
                engine.try_borrow_mut()?.advance(py, &run, mono, wall)?;
            if let Some(ticket) = ticket {
                risk.call_method1("notify_external", (ticket,))?;
            }
            if !notices.is_empty() {
                pump.call_method1("_deliver", (notices,))?;
            }
            for cmd in commands {
                let cmd = Bound::new(py, cmd)?;
                let coro = pump.call_method1("_command", (perform, make_feed, logger, &cmd))?;
                let task = loop_.call_method1("create_task", (coro,))?;
                tasks.set_item(&task, cmd)?;
                task.call_method1("add_done_callback", (&done,))?;
            }
            if finished {
                return Ok(());
            }
            runner.call_method1("run", (pump.call_method1("_wait", (wake,))?,))?;
        }
    })();
    pump.setattr("_active", false)?;
    book.setattr("on_change", py.None())?;
    risk.setattr("on_change", py.None())?;
    if let Some(cancel) = cancel {
        cancel.setattr("notify", py.None())?;
    }
    if !tasks.is_empty() {
        if book.getattr("execution")?.eq(&run)? {
            engine.try_borrow_mut()?.stop_engine(&run, false)?;
        }
        pump.call_method0("_wake_calls")?;
    }
    // Runner.close 取消尚未退出的策略并等正在调用 SDK 的工作线程返回。
    let closed = runner.call_method0("close");
    tasks.clear();
    completed.call_method0("clear")?;
    engine.try_borrow_mut()?.release_queued(py)?;
    scope.call_method1("__exit__", (py.None(), py.None(), py.None()))?;
    closed?;
    if let Err(error) = &result {
        if error.matches(
            py,
            py.import("axile.executor.termination")?
                .getattr("ExecutionTerminated")?,
        )? {
            let partial = pump.call_method0("partial_result")?;
            if partial.is_truthy()? {
                error.value(py).setattr("raw_result", partial)?;
            }
        }
    }
    result
}

struct Driver<'a, 'py> {
    pump: &'a Bound<'py, PyAny>,
    engine: &'a Bound<'py, PyExecutor>,
    run: &'a str,
    clock: &'a Bound<'py, PyAny>,
    book: &'a Bound<'py, PyAny>,
    native: Option<&'a crate::runtime::clock::Clock>,
}

impl Driver<'_, '_> {
    fn monotonic(&self) -> PyResult<f64> {
        match self.native {
            Some(clock) => Ok(clock.monotonic()),
            None => self.clock.call_method0("monotonic")?.extract(),
        }
    }
    fn respond(&mut self, cmd: &PyCommand, result: PyResult<Bound<'_, PyAny>>) -> PyResult<()> {
        let py = self.pump.py();
        let kind = cmd.kind();
        let reply: Answer = match result {
            Ok(value) if kind == "launch" => {
                return self.engine.try_borrow_mut()?.strategy_finished(
                    self.run,
                    cmd.0.leg,
                    value.extract()?,
                );
            }
            Ok(value) => value.extract()?,
            Err(error) => {
                let exc = error.value(py);
                if error.matches(
                    py,
                    py.import("axile.executor.termination")?
                        .getattr("ExecutionTerminated")?,
                )? {
                    if kind == "stop"
                        || kind.starts_with("cleanup_")
                        || !self.book.getattr("execution")?.eq(self.run)?
                    {
                        return Err(error);
                    }
                    self.engine
                        .try_borrow_mut()?
                        .stop_engine(self.run, exc.getattr("mode")?.eq("cancel_pending")?)?;
                    if kind == "launch" {
                        return Ok(());
                    }
                } else if error.is_instance_of::<PyMemoryError>(py)
                    || exc
                        .getattr("requires_session_recovery")
                        .is_ok_and(|v| v.is_truthy().unwrap_or(false))
                    || matches!(
                        kind,
                        "launch" | "plan" | "check_orders" | "query_orders" | "subscribe" | "stop"
                    )
                {
                    return Err(error);
                }
                let failure = py
                    .import("axile.executor.execution_pump")?
                    .call_method1("failure", (exc,))?
                    .extract()?;
                error.print(py);
                (Some(failure), None, None, vec![], None)
            }
        };
        if !self.book.getattr("execution")?.eq(self.run)? {
            self.pump.call_method1("checkpoint", (&cmd.0.symbol,))?;
        }
        let now = self.monotonic()?;
        self.engine
            .try_borrow_mut()?
            .respond(py, self.run, cmd, reply, now)
    }
}
