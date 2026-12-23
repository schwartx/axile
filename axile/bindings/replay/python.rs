//! 独立账本和账户录制共用时钟、事件队列与写入流程。
use crate::bindings::clock::AccountClock;
use axile_core::runtime::replay::{stopped, Binding, Stream};
use axile_replay::{RawWriter, ReplayError};
use pyo3::{
    exceptions::{PyBlockingIOError, PyValueError},
    prelude::*,
};
use std::path::Path;

fn error(e: ReplayError) -> PyErr {
    match e.code.as_str() {
        "REPLAY_BUSY" => PyBlockingIOError::new_err("replay_writer_busy"),
        "REPLAY_BUDGET" => PyValueError::new_err("replay_capture_budget"),
        "REPLAY_DISK_SPACE" => PyValueError::new_err("replay_disk_space_low"),
        _ => PyValueError::new_err("replay_writer_error"),
    }
}

#[pyclass(name = "ReplayCapture", module = "axile.shared._native._trading")]
pub(crate) struct Capture(pub(crate) Binding);

#[pymethods]
impl Capture {
    #[new]
    fn new(clock: &AccountClock) -> Self {
        Self(Binding::new(Stream::new(), clock.0.clone()))
    }
    #[staticmethod]
    fn open(
        py: Python<'_>,
        root: &str,
        account: u64,
        recording: &str,
        context: &str,
    ) -> PyResult<PendingWriter> {
        py.detach(|| RawWriter::new(Path::new(root), account, recording, context))
            .map(|writer| PendingWriter(Some(writer)))
            .map_err(error)
    }
    fn start(&mut self, mut writer: PyRefMut<'_, PendingWriter>) -> PyResult<()> {
        let writer = writer.0.take().ok_or_else(|| error(stopped()))?;
        self.0.stream.lock().unwrap().start(writer).map_err(error)
    }
    fn poll(&self, time: u64) -> PyResult<()> {
        self.0.stream.lock().unwrap().poll(time).map_err(error)
    }
    fn finish(&self, py: Python<'_>, abort: bool) -> PyResult<()> {
        let stream = self.0.stream.clone();
        py.detach(move || Stream::finish(&stream, abort))
            .map_err(error)
    }
}

#[pyclass(unsendable)]
struct PendingWriter(Option<RawWriter>);
