//! Single account FIFO. Events can arrive before the previous owner releases the file lock.
use crate::{common::JS_SAFE, failure, io_error, RawWriter, ReplayResult};
use serde::Serialize;
use std::{
    sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc::{sync_channel, Receiver, SyncSender, TrySendError},
        Arc,
    },
    thread::{self, JoinHandle},
};

const QUEUE_BYTES: usize = 8 * 1024 * 1024;
#[derive(Serialize)]
struct Observation<'a, T> {
    schema_version: u8,
    recording_id: &'a str,
    capture_seq: u64,
    time_us: u64,
    topic: &'a str,
    data: T,
}

fn encode<T: Serialize>(
    writer: &RawWriter,
    seq: &mut u64,
    time_us: u64,
    topic: &str,
    data: T,
) -> ReplayResult<Vec<u8>> {
    *seq += 1;
    let event = Observation {
        schema_version: 2,
        recording_id: writer.recording(),
        capture_seq: *seq,
        time_us,
        topic,
        data,
    };
    serde_json::to_vec(&event).map_err(io_error)
}

enum Message<T> {
    Event(u64, String, T, usize),
    Frame(u64, T, T, usize),
    Poll(u64),
    Seal,
    Finish,
}

/// The producer never owns a database connection. Dropping it without finish
/// publishes the valid prefix but does not mark a truncated stream closed.
pub struct Recorder<T> {
    sender: Option<SyncSender<Message<T>>>,
    receiver: Option<std::sync::Mutex<Receiver<Message<T>>>>,
    bytes: Arc<AtomicUsize>,
    last_time: u64,
    sequence: u64,
}

pub struct Drain(JoinHandle<ReplayResult<()>>);
impl Drain {
    pub fn stopped(&self) -> bool {
        self.0.is_finished()
    }
    pub fn join(self) -> ReplayResult<()> {
        self.0
            .join()
            .map_err(|_| failure("IO", "replay writer panicked"))?
    }
}

impl<T: Serialize + Send + 'static> Recorder<T> {
    pub fn new() -> Self {
        let (sender, receiver) = sync_channel(8192);
        Self {
            sender: Some(sender),
            receiver: Some(std::sync::Mutex::new(receiver)),
            bytes: Arc::default(),
            last_time: 0,
            sequence: 0,
        }
    }
    pub fn sequence(&self) -> u64 {
        self.sequence
    }
    pub fn stopped(&self) -> bool {
        self.sender.is_none()
    }
    pub fn abort(&mut self) {
        self.sender = None;
    }
    pub fn start(&mut self, mut writer: RawWriter) -> ReplayResult<Drain> {
        let receiver = self
            .receiver
            .take()
            .ok_or_else(|| failure("BUSY", "recorder already started"))?
            .into_inner()
            .map_err(|_| failure("STOPPED", "queue poisoned"))?;
        let bytes = self.bytes.clone();
        let worker = thread::Builder::new()
            .name("replay-writer".into())
            .spawn(move || {
                let mut seq = 0;
                for message in receiver {
                    match message {
                        Message::Event(time_us, topic, data, size) => {
                            bytes.fetch_sub(size, Ordering::Relaxed);
                            writer.append(&encode(&writer, &mut seq, time_us, &topic, data)?)?;
                        }
                        Message::Frame(time, order, trade, size) => {
                            bytes.fetch_sub(size, Ordering::Relaxed);
                            let order = encode(&writer, &mut seq, time, "/order", order)?;
                            let trade = encode(&writer, &mut seq, time, "/trade", trade)?;
                            writer.append_frame(&order, &trade)?;
                        }
                        Message::Poll(time) => writer.poll(time)?,
                        Message::Seal => writer.seal()?,
                        Message::Finish => return writer.finish(),
                    }
                }
                writer.seal()?;
                Err(failure("STOPPED", "incomplete replay stream"))
            })
            .map_err(io_error)?;
        Ok(Drain(worker))
    }
    fn enqueue(&mut self, time: u64, message: Message<T>) -> ReplayResult<()> {
        let sender = self
            .sender
            .as_ref()
            .ok_or_else(|| failure("STOPPED", "capture stopped"))?;
        if time < self.last_time || time > JS_SAFE {
            self.abort();
            return Err(failure("INVALID_REQUEST", "invalid capture clock"));
        }
        if let Err(err) = sender.try_send(message) {
            self.abort();
            return Err(match err {
                TrySendError::Full(_) => failure("BUDGET", "replay queue full"),
                TrySendError::Disconnected(_) => failure("STOPPED", "replay writer stopped"),
            });
        }
        self.last_time = time;
        Ok(())
    }
    /// heap_bytes includes all owned payload buffers; the encoded envelope is checked again by RawWriter.
    pub fn observe(
        &mut self,
        time: u64,
        topic: &str,
        data: T,
        heap_bytes: usize,
    ) -> ReplayResult<()> {
        if topic.len() > 512 {
            self.abort();
            return Err(failure("BUDGET", "topic length"));
        }
        let size = self.reserve(heap_bytes.saturating_add(topic.len()))?;
        self.enqueue(time, Message::Event(time, topic.into(), data, size))?;
        self.sequence += 1;
        Ok(())
    }
    /// Admit the entire fill frame or neither observation. V2 consumers expect adjacent rows.
    pub fn frame(&mut self, time: u64, order: T, trade: T, heap_bytes: usize) -> ReplayResult<()> {
        let size = self.reserve(heap_bytes)?;
        self.enqueue(time, Message::Frame(time, order, trade, size))?;
        self.sequence += 2;
        Ok(())
    }
    fn reserve(&mut self, heap_bytes: usize) -> ReplayResult<usize> {
        let size = heap_bytes.saturating_add(std::mem::size_of::<Message<T>>());
        if self.bytes.load(Ordering::Relaxed).saturating_add(size) > QUEUE_BYTES {
            self.abort();
            return Err(failure("BUDGET", "capture bytes"));
        }
        self.bytes.fetch_add(size, Ordering::Relaxed);
        Ok(size)
    }
    pub fn poll(&mut self, time: u64) -> ReplayResult<()> {
        self.enqueue(time, Message::Poll(time))
    }
    pub fn seal(&mut self) -> ReplayResult<()> {
        self.enqueue(self.last_time, Message::Seal)
    }
    /// Only the lifecycle owner may wait for draining, never a trading callback.
    pub fn finish(mut self, drain: Drain) -> ReplayResult<()> {
        if let Some(sender) = self.sender.take() {
            let _ = sender.send(Message::Finish);
        }
        drain.join()
    }
}
impl<T: Serialize + Send + 'static> Default for Recorder<T> {
    fn default() -> Self {
        Self::new()
    }
}
