use std::{
    fs::{File, OpenOptions},
    path::Path,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

use crate::common::{failure, ReplayResult};
use rusqlite::{types::Value, Connection, OpenFlags};
use serde_json::Value as Json;
fn error(error: impl std::fmt::Display) -> crate::ReplayError {
    failure("INDEX", error.to_string())
}

pub(super) fn lookup_rows(
    connection: &Connection,
    operation: &str,
    input: Vec<Json>,
) -> ReplayResult<(Vec<String>, Vec<Vec<Value>>)> {
    if input.len() > 144 {
        return Err(failure("BUDGET", "replay lookup parameters"));
    }
    let values = input
        .into_iter()
        .map(|v| match v {
            Json::String(v) => Ok(Value::Text(v)),
            Json::Number(v) => v
                .as_i64()
                .map(Value::Integer)
                .ok_or_else(|| failure("INPUT", "replay lookup integer")),
            _ => Err(failure("INPUT", "replay lookup scalar")),
        })
        .collect::<ReplayResult<Vec<_>>>()?;
    let sql = crate::queries::query(operation, values.len()).map_err(|v| failure("INPUT", v))?;
    let mut statement = connection.prepare_cached(&sql).map_err(error)?;
    let columns = statement
        .column_names()
        .iter()
        .map(|v| v.to_string())
        .collect::<Vec<_>>();
    let mut cursor = statement
        .query(rusqlite::params_from_iter(values))
        .map_err(error)?;
    let mut rows = Vec::new();
    let mut bytes = 0;
    while let Some(row) = cursor.next().map_err(error)? {
        if rows.len() == 256 {
            return Err(failure("BUDGET", "replay lookup rows"));
        }
        let mut result = Vec::new();
        for index in 0..columns.len() {
            let value: Value = row.get(index).map_err(error)?;
            bytes += match &value {
                Value::Text(v) => v.len(),
                Value::Blob(v) => v.len(),
                _ => 8,
            };
            if bytes > 1024 * 1024 {
                return Err(failure("BUDGET", "replay lookup bytes"));
            }
            result.push(value);
        }
        rows.push(result);
    }
    Ok((columns, rows))
}

/// One read transaction. Returning true from cancel interrupts SQLite.
pub struct ReplayIndex(Connection);
impl ReplayIndex {
    pub fn open(
        root: &std::path::Path,
        account: u64,
        cancel: impl FnMut() -> bool + Send + std::panic::RefUnwindSafe + 'static,
    ) -> ReplayResult<Self> {
        let dir = crate::common::account_directory(root, account, false)?;
        let path = crate::common::child_file(&dir, ".replay-v2.sqlite")?;
        Self::open_path(&path, cancel)
    }
    pub fn open_path(
        path: &std::path::Path,
        cancel: impl FnMut() -> bool + Send + std::panic::RefUnwindSafe + 'static,
    ) -> ReplayResult<Self> {
        if std::fs::symlink_metadata(path)
            .map_err(crate::io_error)?
            .file_type()
            .is_symlink()
        {
            return Err(failure("PATH", "replay index is a symlink"));
        }
        let db =
            Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(error)?;
        db.set_prepared_statement_cache_capacity(64);
        db.busy_timeout(std::time::Duration::from_millis(100))
            .map_err(error)?;
        db.execute_batch("PRAGMA query_only=ON; PRAGMA cache_size=-2048; PRAGMA mmap_size=0; PRAGMA temp_store=FILE;").map_err(error)?;
        db.progress_handler(100, Some(cancel));
        db.execute_batch("BEGIN").map_err(error)?;
        Ok(Self(db))
    }
    pub fn metadata(&self, request: &Json, budget: &ReadBudget) -> ReplayResult<Json> {
        let out = crate::pages::metadata(&self.0, request, budget);
        budget.check()?;
        out
    }

    pub fn claim_owner(root: &Path) -> ReplayResult<File> {
        let directory = root.canonicalize().map_err(crate::io_error)?;
        let path = crate::child_file(&directory, ".read-owner-v2.lock")?;
        let file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .map_err(crate::io_error)?;
        fs2::FileExt::try_lock_exclusive(&file)
            .map_err(|_| failure("BUSY", "read executor still owns replay I/O"))?;
        Ok(file)
    }

    pub fn pin(root: &Path, account: u64, recording: &str) -> ReplayResult<File> {
        let directory = crate::account_directory(root, account, false)?;
        crate::identifier(recording)?;
        let path = crate::child_file(&directory, &format!(".raw-{recording}.lock"))?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .map_err(crate::io_error)?;
        fs2::FileExt::try_lock_shared(&file).map_err(crate::io_error)?;
        Ok(file)
    }
}

/// SQLite reports in groups of 100 instructions. Charge the unfinished group even on cancellation.
pub struct ReadBudget {
    started: Instant,
    deadline: Mutex<Instant>,
    remaining: usize,
    canceled: AtomicBool,
    steps: AtomicUsize,
    bytes: AtomicUsize,
}

impl ReadBudget {
    pub const STEPS: usize = 200_000;

    pub fn new(remaining: usize, deadline: Instant) -> Arc<Self> {
        Arc::new(Self {
            started: Instant::now(),
            deadline: Mutex::new(deadline),
            remaining,
            canceled: false.into(),
            steps: 100.into(),
            bytes: 0.into(),
        })
    }

    pub fn usage(&self) -> (usize, usize) {
        (self.steps.load(Relaxed), self.bytes.load(Relaxed))
    }

    pub fn renew(&self, deadline: Instant) {
        *self.deadline.lock().unwrap() = deadline;
    }

    pub fn cancel(&self) {
        self.canceled.store(true, Relaxed);
    }

    pub fn canceled(&self) -> bool {
        self.canceled.load(Relaxed) || Instant::now() >= *self.deadline.lock().unwrap()
    }

    pub fn check(&self) -> ReplayResult<()> {
        let steps = self.steps.load(Relaxed);
        if self.canceled() {
            return Err(failure("READ_CANCELED", "409"));
        }
        if steps > self.remaining {
            return Err(failure("ROOT_INDEX_BUDGET", "413"));
        }
        if steps > Self::STEPS {
            return Err(failure("INDEX_BUDGET", "413"));
        }
        if self.started.elapsed() > Duration::from_secs(2) {
            return Err(failure("INDEX_DEADLINE", "408"));
        }
        Ok(())
    }

    pub(crate) fn charge(&self, steps: usize, bytes: usize) -> ReplayResult<()> {
        self.bytes.fetch_add(bytes, Relaxed);
        self.steps.fetch_add(steps, Relaxed);
        self.check()
    }

    pub fn progress(
        self: &Arc<Self>,
    ) -> impl FnMut() -> bool + Send + std::panic::RefUnwindSafe + 'static {
        let budget = self.clone();
        move || budget.charge(100, 0).is_err()
    }
}
