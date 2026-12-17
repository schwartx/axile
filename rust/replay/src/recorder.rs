use crate::{
    common::{failure, io_error, JS_SAFE},
    RawWriter, ReplayResult,
};
use serde::Serialize;
use std::{
    path::Path,
    sync::mpsc::{sync_channel, SyncSender, TrySendError},
    thread::{self, JoinHandle},
};

#[derive(Serialize)]
struct Observation<'a, T> {
    schema_version: u8,
    recording_id: &'a str,
    capture_seq: u64,
    time_us: u64,
    topic: &'a str,
    data: T,
}

enum Message<T> {
    Event(u64, String, T),
    Poll(u64),
    Seal,
    Finish,
}

/// Single-producer account stream. T must be an owned, bounded, sanitized raw-v2
/// payload (typically a channel-independent enum). Capacity counts messages, not bytes.
/// Only finish marks a recording complete; dropping the handle leaves it recoverable.
pub struct Recorder<T> {
    sender: Option<SyncSender<Message<T>>>,
    worker: JoinHandle<ReplayResult<()>>,
    last_time: u64,
}

impl<T: Serialize + Send + 'static> Recorder<T> {
    /// Open synchronously outside the trading path. The supplied clock is in microseconds.
    pub fn open(
        root: &Path,
        account: u64,
        recording: &str,
        context: &str,
        capacity: usize,
    ) -> ReplayResult<Self> {
        if capacity == 0 {
            return Err(failure("BUDGET", "empty replay queue"));
        }
        let mut writer = RawWriter::new(root, account, recording, context)?;
        let recording = recording.to_owned();
        let (sender, receiver) = sync_channel(capacity);
        let worker = thread::Builder::new()
            .name(format!("replay-{account}"))
            .spawn(move || {
                let mut seq = 0;
                for message in receiver {
                    match message {
                        Message::Event(time_us, topic, data) => {
                            seq += 1;
                            let event = Observation {
                                schema_version: 2,
                                recording_id: &recording,
                                capture_seq: seq,
                                time_us,
                                topic: &topic,
                                data,
                            };
                            writer.append(&serde_json::to_vec(&event).map_err(io_error)?)?;
                        }
                        Message::Seal => writer.seal()?,
                        Message::Poll(time) => writer.poll(time)?,
                        Message::Finish => return writer.finish(),
                    }
                }
                writer.seal()?;
                Err(failure("STOPPED", "incomplete replay stream"))
            })
            .map_err(io_error)?;
        Ok(Self {
            sender: Some(sender),
            worker,
            last_time: 0,
        })
    }

    /// Never wait for queue space. A lost observation retires the stream rather
    /// than allowing a later event to hide the gap.
    fn enqueue(&mut self, time: u64, message: Message<T>) -> ReplayResult<()> {
        let sender = self
            .sender
            .as_ref()
            .ok_or_else(|| failure("STOPPED", "capture stopped"))?;
        if time < self.last_time || time > JS_SAFE {
            self.sender = None;
            return Err(failure("INVALID_REQUEST", "invalid capture clock"));
        }
        if let Err(err) = sender.try_send(message) {
            self.sender = None;
            return Err(match err {
                TrySendError::Full(_) => failure("BUDGET", "replay queue full"),
                TrySendError::Disconnected(_) => failure("STOPPED", "replay writer stopped"),
            });
        }
        self.last_time = time;
        Ok(())
    }

    /// Success means queued, not committed. Capture order is FIFO, even for equal timestamps.
    pub fn observe(&mut self, time_us: u64, topic: impl Into<String>, data: T) -> ReplayResult<()> {
        self.enqueue(time_us, Message::Event(time_us, topic.into(), data))
    }
    pub fn poll(&mut self, time_us: u64) -> ReplayResult<()> {
        self.enqueue(time_us, Message::Poll(time_us))
    }
    pub fn seal(&mut self) -> ReplayResult<()> {
        self.enqueue(self.last_time, Message::Seal)
    }
    /// Drain and join off the trading path, surfacing asynchronous writer errors.
    pub fn finish(self) -> ReplayResult<()> {
        if let Some(sender) = self.sender {
            let _ = sender.send(Message::Finish);
        }
        self.worker
            .join()
            .map_err(|_| failure("IO", "replay writer panicked"))?
    }
}
