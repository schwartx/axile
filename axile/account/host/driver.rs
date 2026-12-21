//! 账户循环独占执行状态。asyncio 只运行算法协程和阻塞 SDK 调用。
use super::{
    commands,
    context::Leg,
    dispatch,
    engine::{Answer, Notification, PyCommand},
    executor::PyExecutor,
    planning, PyLedger,
};
use crate::runtime::{clock::Clock, Control};
use pyo3::{
    exceptions::{PyMemoryError, PyRuntimeError},
    prelude::*,
    types::{PyDict, PyList},
};
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
};

#[pyclass(frozen)]
pub(super) struct Run {
    pub key: String,
    pub owner: Py<PyAny>,
    pub book: Py<PyLedger>,
    pub engine: Py<PyExecutor>,
    pub clock: Arc<Clock>,
    pub inputs: Py<PyDict>,
    pub strategies: Py<PyDict>,
    pub legs: Py<PyDict>,
    pub guard: Py<PyAny>,
    control: Arc<Control>,
    waiting: Mutex<HashMap<u64, (u64, Py<PyAny>)>>,
    completed: Py<PyList>,
    event: Py<PyAny>,
    event_loop: Py<PyAny>,
    active: AtomicBool,
    posted: AtomicBool,
}

impl Run {
    pub fn input<'py>(&self, py: Python<'py>, name: &str) -> PyResult<Bound<'py, PyAny>> {
        self.inputs.bind(py).as_any().get_item(name)
    }
    pub fn strategy<'py>(&self, py: Python<'py>, symbol: &str) -> PyResult<Bound<'py, PyAny>> {
        self.strategies.bind(py).as_any().get_item(symbol)
    }
    pub fn checkpoint(&self, py: Python<'_>) -> PyResult<()> {
        Ok(self
            .control
            .checkpoint(self.book.try_borrow(py)?.0.interruption())?)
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
        run.event.call_method0(py, "set")?;
        Ok(future)
    }
    fn deliver(&self, py: Python<'_>, notices: Vec<Notification>) -> PyResult<()> {
        for (ticket, status, handle, error, trade) in notices {
            let holder = self.waiting.lock().unwrap().remove(&ticket);
            let Some((_, future)) = holder else { continue };
            let f = future.bind(py);
            if f.call_method0("done")?.is_truthy()? {
                continue;
            }
            if let Some(error) = error {
                let exc = py
                    .import("axile.algorithms.core.context")?
                    .call_method1("ExecutionError", error)?;
                f.call_method1("set_exception", (exc,))?;
            } else {
                f.call_method1("set_result", ((status, handle, trade),))?;
            }
        }
        Ok(())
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
    fn withdraw(&self, py: Python<'_>, ticket: u64, future: &Bound<'_, PyAny>) -> PyResult<()> {
        let holder = self.waiting.lock().unwrap().remove(&ticket);
        if let Some((leg, _)) = holder {
            if future.call_method0("cancelled")?.is_truthy()? {
                self.engine
                    .try_borrow_mut(py)?
                    .withdraw(&self.key, leg, ticket);
                self.event.call_method0(py, "set")?;
            }
        }
        Ok(())
    }
    fn wake(&self, py: Python<'_>) -> PyResult<()> {
        self.posted.store(false, Ordering::Release);
        self.event.call_method0(py, "set")?;
        Ok(())
    }
    #[pyo3(signature=(_interrupted=false))]
    fn signal(slf: &Bound<'_, Self>, _interrupted: bool) -> PyResult<()> {
        let run = slf.get();
        if run.active.load(Ordering::Acquire) && !run.posted.swap(true, Ordering::AcqRel) {
            run.event_loop.call_method1(
                slf.py(),
                "call_soon_threadsafe",
                (slf.getattr("wake")?,),
            )?;
        }
        Ok(())
    }
    fn finished(&self, task: &Bound<'_, PyAny>) -> PyResult<()> {
        if self.active.load(Ordering::Acquire) {
            self.completed.bind(task.py()).append(task)?;
            self.event.call_method0(task.py(), "set")?;
        }
        Ok(())
    }
    fn authorize_exercise(&self, py: Python<'_>, cmd: &PyCommand) -> PyResult<()> {
        self.exercise(py, cmd)
    }
    fn perform(slf: &Bound<'_, Self>, cmd: &Bound<'_, PyCommand>) -> PyResult<Answer> {
        let py = slf.py();
        let run = slf.get();
        let guard = run.guard.bind(py);
        let result =
            dispatch::with_command(guard, run.engine.bind(py).as_any(), cmd.as_any(), || {
                commands::perform(slf, cmd)
            });
        let next = run.engine.try_borrow_mut(py)?.discard_operation(
            py,
            cmd.get().0.ticket,
            run.clock.ms(),
        )?;
        guard.getattr("risk")?.call_method1("signal", (next,))?;
        result
    }
}

pub(crate) fn drive<'py>(
    owner: &Bound<'py, PyAny>,
    key: &str,
    inputs: &Bound<'py, PyDict>,
    guard: &Bound<'py, PyAny>,
    control: Arc<Control>,
    deadline: Option<f64>,
) -> PyResult<Bound<'py, PyAny>> {
    let py = owner.py();
    let clock = control.clock.clone();
    let book = owner.getattr("ledger")?.cast_into::<PyLedger>()?;
    let risk = guard.getattr("risk")?;
    let limit = owner
        .getattr("plugin")?
        .getattr("max_parallel_symbols")?
        .extract::<Option<usize>>()?;
    let parallel = (std::thread::available_parallelism().map_or(1, usize::from) * 4).clamp(8, 32);
    let engine = Bound::new(
        py,
        PyExecutor::new(
            py,
            book.clone().unbind(),
            risk.extract()?,
            key,
            deadline,
            (guard.getattr("broker_type")?.eq("ctp")?, true),
            limit.map_or(parallel, |max| max.min(parallel)),
            &inputs.as_any().get_item("prepared")?,
            guard.getattr("instance_id")?.extract()?,
        )?,
    )?;
    let aio = py.import("asyncio")?;
    let runner = aio.call_method0("Runner")?;
    let event_loop = runner.call_method0("get_loop")?;
    let event = aio.call_method0("Event")?;
    let run = Bound::new(
        py,
        Run {
            key: key.into(),
            owner: owner.clone().unbind(),
            book: book.clone().unbind(),
            engine: engine.clone().unbind(),
            clock,
            control,
            inputs: inputs.clone().unbind(),
            strategies: PyDict::new(py).unbind(),
            legs: PyDict::new(py).unbind(),
            guard: guard.clone().unbind(),
            waiting: Mutex::default(),
            completed: PyList::empty(py).unbind(),
            event: event.clone().unbind(),
            event_loop: event_loop.clone().unbind(),
            active: true.into(),
            posted: false.into(),
        },
    )?;
    let state = run.get();
    let tasks = PyDict::new(py);
    let completed = state.completed.bind(py);
    let done = run.getattr("finished")?;
    let signal = run.getattr("signal")?;
    let callbacks = py.import("axile.algorithms.core.context")?;
    let result =
        (|| -> PyResult<()> {
            book.setattr("on_change", &signal)?;
            risk.setattr("on_change", &signal)?;
            loop {
                event.call_method0("clear")?;
                for task in completed.iter() {
                    let cmd = tasks
                        .call_method1("pop", (&task,))?
                        .cast_into::<PyCommand>()?;
                    if cmd.get().kind() == "launch" {
                        state.close_leg(py, cmd.get().0.leg)?;
                    }
                    respond(&run, cmd.get(), task.call_method0("result"))?;
                }
                completed.call_method0("clear")?;
                if !book.getattr("execution")?.eq(key)? {
                    state.checkpoint(py)?;
                    return Err(PyRuntimeError::new_err("执行账本已切换"));
                }
                let mode = state.control.active(book.try_borrow()?.0.interruption());
                if let Some(mode) = mode {
                    engine
                        .try_borrow_mut()?
                        .stop_engine(key, mode["mode"] == "cancel_pending")?;
                    risk.call_method0("wake")?;
                }
                let (commands, notices, wake, finished, ticket) = engine
                    .try_borrow_mut()?
                    .advance(py, key, state.clock.monotonic(), state.clock.ms())?;
                if let Some(ticket) = ticket {
                    risk.call_method1("notify_external", (ticket,))?;
                }
                state.deliver(py, notices)?;
                for cmd in commands {
                    let cmd = Bound::new(py, cmd)?;
                    let coro = if cmd.get().kind() == "launch" {
                        callbacks.call_method1("_invoke", (&run, &cmd))?
                    } else {
                        owner.call_method1("invoke", (run.getattr("perform")?, &cmd))?
                    };
                    let task = event_loop.call_method1("create_task", (coro,))?;
                    tasks.set_item(&task, cmd)?;
                    task.call_method1("add_done_callback", (&done,))?;
                }
                if finished {
                    return Ok(());
                }
                let wait = callbacks
                    .call_method1("_wait", (&event, guard.getattr("wait_clock")?, wake))?;
                runner.call_method1("run", (wait,))?;
            }
        })();
    state.active.store(false, Ordering::Release);
    book.setattr("on_change", py.None())?;
    risk.setattr("on_change", py.None())?;
    if !tasks.is_empty() {
        if book.getattr("execution")?.eq(key)? {
            engine.try_borrow_mut()?.stop_engine(key, false)?;
        }
        risk.call_method0("wake")?;
    }
    // Runner 关闭时等待所有 SDK 调用退出，再释放额度和行情订阅。
    let closed = runner.call_method0("close");
    for leg in state.legs.bind(py).keys().extract::<Vec<u64>>()? {
        state.close_leg(py, leg)?;
    }
    completed.call_method0("clear")?;
    engine.try_borrow_mut()?.release_queued(py)?;
    closed?;
    result?;
    planning::result(py, state)
}

fn respond(
    run: &Bound<'_, Run>,
    cmd: &PyCommand,
    result: PyResult<Bound<'_, PyAny>>,
) -> PyResult<()> {
    let py = run.py();
    let state = run.get();
    let engine = state.engine.bind(py);
    let kind = cmd.kind();
    let key = &state.key;
    let reply: Answer = match result {
        Ok(_) if kind == "launch" => {
            return engine
                .try_borrow_mut()?
                .strategy_finished(key, cmd.0.leg, None)
        }
        Ok(value) => value.extract()?,
        Err(err) => {
            let exc = err.value(py);
            if err.matches(
                py,
                py.import("axile.shared.termination")?
                    .getattr("ExecutionTerminated")?,
            )? {
                if kind == "stop"
                    || kind.starts_with("cleanup_")
                    || !state.book.bind(py).getattr("execution")?.eq(key)?
                {
                    return Err(err);
                }
                engine
                    .try_borrow_mut()?
                    .stop_engine(key, exc.getattr("mode")?.eq("cancel_pending")?)?;
                if kind == "launch" {
                    return Ok(());
                }
            } else if err.is_instance_of::<PyMemoryError>(py)
                || exc
                    .getattr("requires_session_recovery")
                    .is_ok_and(|v| v.is_truthy().unwrap_or(false))
                || matches!(
                    kind,
                    "plan" | "check_orders" | "query_orders" | "subscribe" | "stop"
                )
            {
                return Err(err);
            }
            let failure = commands::failure(py, &err)?;
            err.print(py);
            if kind == "launch" {
                return engine
                    .try_borrow_mut()?
                    .strategy_finished(key, cmd.0.leg, Some(failure));
            }
            (Some(failure), None, None, vec![], None)
        }
    };
    if !state.book.bind(py).getattr("execution")?.eq(key)? {
        state.checkpoint(py)?;
    }
    engine
        .try_borrow_mut()?
        .respond(py, key, cmd, reply, state.clock.monotonic())
}
