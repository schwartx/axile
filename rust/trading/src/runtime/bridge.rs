//! 传输线程不拿 GIL。Python 只接收业务调用和取消事件，每个读者至多积压一帧。
use super::execution::Command;
use pyo3::{exceptions::PyConnectionError, prelude::*, types::PyBytes};
use std::{
    pin::Pin,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    task::{Context, Poll},
};
use tokio::sync::{mpsc, Mutex};
use tokio_stream::Stream;
use tonic::{metadata::MetadataValue, Status, Streaming};

type Reply = Result<Vec<u8>, Status>;
pub(super) type Event = (u64, Option<Call>);

#[derive(Clone)]
pub(super) struct Bridge {
    events: mpsc::UnboundedSender<Event>,
    next: Arc<AtomicU64>,
}

impl Bridge {
    pub(super) fn new(events: mpsc::UnboundedSender<Event>) -> Self {
        Self {
            events,
            next: Arc::default(),
        }
    }

    pub(super) fn start(
        &self,
        method: &str,
        web: bool,
        data: Vec<u8>,
        input: Option<Streaming<Vec<u8>>>,
        command: Option<Command>,
    ) -> Result<Replies, Status> {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel(1);
        let call = Call {
            method: method.to_owned(),
            web,
            data,
            command,
            input: input.map(|stream| Arc::new(Mutex::new(stream))),
            output: Some(tx),
        };
        self.events
            .send((id, Some(call)))
            .map_err(|_| Status::unavailable("账户已关闭"))?;
        Ok(Replies {
            id,
            rx,
            events: self.events.clone(),
        })
    }
}

pub(super) struct Replies {
    id: u64,
    rx: mpsc::Receiver<Reply>,
    events: mpsc::UnboundedSender<Event>,
}

impl Stream for Replies {
    type Item = Reply;
    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Reply>> {
        self.rx.poll_recv(cx)
    }
}

impl Drop for Replies {
    fn drop(&mut self) {
        if !self.rx.is_closed() {
            let _ = self.events.send((self.id, None));
        }
    }
}

#[pyclass]
pub(super) struct Call {
    #[pyo3(get)]
    method: String,
    #[pyo3(get)]
    web: bool,
    command: Option<Command>,
    data: Vec<u8>,
    input: Option<Arc<Mutex<Streaming<Vec<u8>>>>>,
    output: Option<mpsc::Sender<Reply>>,
}

#[pymethods]
impl Call {
    fn take_command(&mut self) -> Option<Command> {
        self.command.take()
    }

    #[getter]
    fn data<'py>(&self, py: Python<'py>) -> Bound<'py, PyBytes> {
        PyBytes::new(py, &self.data)
    }

    fn cancelled(&self) -> bool {
        self.output.as_ref().is_none_or(mpsc::Sender::is_closed)
    }

    fn finish(&mut self, reply: Option<Vec<u8>>) {
        if let (Some(tx), Some(data)) = (self.output.take(), reply) {
            let _ = tx.try_send(Ok(data));
        }
    }

    fn fail(&mut self, code: i32, message: String, details: Option<&[u8]>) {
        let mut error = Status::new(code.into(), message);
        if let Some(details) = details {
            error
                .metadata_mut()
                .insert_bin("axile-error-bin", MetadataValue::from_bytes(details));
        }
        if let Some(tx) = self.output.take() {
            let _ = tx.try_send(Err(error));
        }
    }

    fn write<'py>(&self, py: Python<'py>, data: Vec<u8>) -> PyResult<Bound<'py, PyAny>> {
        let tx = self.output.as_ref().ok_or_else(closed)?.clone();
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            tx.send(Ok(data)).await.map_err(|_| closed())
        })
    }

    fn read<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let input = self.input.as_ref().ok_or_else(closed)?.clone();
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            input
                .lock()
                .await
                .message()
                .await
                .map_err(|_| closed())?
                .ok_or_else(closed)
        })
    }
}

fn closed() -> PyErr {
    PyConnectionError::new_err("账户流已关闭")
}
