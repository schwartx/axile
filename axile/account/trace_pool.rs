//! Only the background worker creates files. Business threads take one
//! nonblocking checkout attempt and keep the successful lease in TLS.
use axile_trace::{ParkedWriter, Writer};
use std::{
    fs, io,
    num::NonZeroU128,
    path::PathBuf,
    sync::{
        atomic::{AtomicU64, Ordering::Relaxed},
        Arc, Mutex, OnceLock,
    },
    thread::{self, Thread},
    time::Duration,
};
use uuid::Uuid;

const STARTUP_RINGS: usize = 4;
const SPARES: usize = 2;
type Idle = (NonZeroU128, ParkedWriter);

// Process lifetime, independent of the rings, collector and archive.
static DROPPED_RECORDS: AtomicU64 = AtomicU64::new(0);
static DROPPED_BINDS: AtomicU64 = AtomicU64::new(0);
static ALLOCATION_FAILURES: AtomicU64 = AtomicU64::new(0);
static EMPTY: AtomicU64 = AtomicU64::new(0);
static BUSY: AtomicU64 = AtomicU64::new(0);

pub fn stats() -> [(&'static str, u64); 5] {
    [
        ("dropped_records", DROPPED_RECORDS.load(Relaxed)),
        ("dropped_binds", DROPPED_BINDS.load(Relaxed)),
        ("allocation_failures", ALLOCATION_FAILURES.load(Relaxed)),
        ("checkout_empty", EMPTY.load(Relaxed)),
        ("checkout_busy", BUSY.load(Relaxed)),
    ]
}

#[derive(Default)]
struct State {
    idle: Vec<Idle>,
    total: usize,
}

struct Pool {
    root: PathBuf,
    pid: u32,
    instance: Uuid,
    state: Mutex<State>,
    worker: OnceLock<Thread>,
}

impl Drop for Pool {
    fn drop(&mut self) {
        if let Some(worker) = self.worker.get() {
            worker.unpark();
        }
    }
}

// Ok(None) means disabled. A busy registry is a miss, never a reason to wait.
fn configured() -> Result<Option<Arc<Pool>>, ()> {
    static CURRENT: Mutex<Option<Arc<Pool>>> = Mutex::new(None);
    let Some(root) = std::env::var_os("AXILE_TRACE_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
    else {
        return Ok(None);
    };
    let pid = std::process::id();
    let mut current = CURRENT.try_lock().map_err(|_| {
        BUSY.fetch_add(1, Relaxed);
    })?;
    if let Some(pool) = current.as_ref().filter(|p| p.pid == pid && p.root == root) {
        return Ok(Some(pool.clone()));
    }
    let pool = Arc::new(Pool {
        root,
        pid,
        instance: Uuid::new_v4(),
        state: Mutex::default(),
        worker: OnceLock::new(),
    });
    let weak = Arc::downgrade(&pool);
    let worker = thread::Builder::new()
        .name("trace-prepare".into())
        .spawn(move || {
            while let Some(pool) = weak.upgrade() {
                pool.refill();
                drop(pool);
                thread::park();
            }
        })
        .map_err(|_| {
            ALLOCATION_FAILURES.fetch_add(1, Relaxed);
        })?;
    let _ = pool.worker.set(worker.thread().clone());
    *current = Some(pool.clone());
    Ok(Some(pool))
}

impl Pool {
    fn allocate(&self) -> io::Result<Idle> {
        let meta = self.root.symlink_metadata()?;
        if !meta.is_dir() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
            if meta.permissions().mode() & 0o077 != 0 {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            builder.mode(0o700);
        }
        let stream = Uuid::new_v4();
        let id = NonZeroU128::new(stream.as_u128()).ok_or(io::ErrorKind::Other)?;
        let dir = self
            .root
            .join(format!("{}-{}-{stream}", self.pid, self.instance.simple()));
        super::command_schema();
        builder.create(&dir)?;
        // The collector must never see a partly allocated file or header.
        let temp = dir.join("initializing");
        let result = (|| {
            let writer = Writer::with_schemas(&temp, 1 << 20)?
                .park()
                .ok_or(io::ErrorKind::Other)?;
            fs::rename(&temp, dir.join("events.ring"))?;
            Ok((id, writer))
        })();
        if result.is_err() {
            let _ = fs::remove_file(temp);
            let _ = fs::remove_dir(dir);
        }
        result
    }

    fn refill(&self) {
        loop {
            {
                let Ok(s) = self.state.lock() else { return };
                if s.total >= STARTUP_RINGS && s.idle.len() >= SPARES {
                    return;
                }
            }
            match self.allocate() {
                Ok(idle) => {
                    let Ok(mut s) = self.state.lock() else { return };
                    s.idle.push(idle);
                    s.total += 1;
                }
                Err(_) => {
                    ALLOCATION_FAILURES.fetch_add(1, Relaxed);
                    // Coalesce requests during cooldown. Retry only on demand.
                    thread::sleep(Duration::from_secs(1));
                    return;
                }
            }
        }
    }

    fn checkout(&self) -> Option<Idle> {
        let Ok(mut s) = self.state.try_lock() else {
            BUSY.fetch_add(1, Relaxed);
            return None;
        };
        let idle = s.idle.pop();
        let replenish = s.idle.len() < SPARES;
        drop(s);
        if replenish {
            if let Some(worker) = self.worker.get() {
                worker.unpark();
            }
        }
        if idle.is_none() {
            EMPTY.fetch_add(1, Relaxed);
        }
        idle
    }
}

pub fn prepare() {
    let _ = configured();
}

pub(super) struct Slot {
    pub(super) active: Option<Writer>,
    owner: Option<(Arc<Pool>, NonZeroU128)>,
    missed: bool,
}

impl Slot {
    pub const fn new() -> Self {
        Self {
            active: None,
            owner: None,
            missed: false,
        }
    }
    pub fn writer(&mut self) -> Option<&mut Writer> {
        if self.active.is_none() {
            self.missed = true;
            let Some(pool) = configured().ok()? else {
                self.missed = false;
                return None;
            };
            let (id, parked) = pool.checkout()?;
            self.missed = false;
            super::STREAM.set(Some(id));
            self.owner = Some((pool, id));
            self.active = Some(parked.resume());
        }
        self.active.as_mut()
    }

    // A model worker can remain idle for the entire execution after one
    // Python call. Keep established leases, but share a newly borrowed spare.
    pub fn share_if_scarce(&mut self) {
        let Some((pool, id)) = &self.owner else {
            return;
        };
        {
            let Ok(mut state) = pool.state.try_lock() else {
                return;
            };
            if state.idle.len() >= SPARES {
                return;
            }
            let Some(writer) = self.active.take() else {
                return;
            };
            state.release(*id, writer);
        }
        super::STREAM.set(None);
        self.owner = None;
    }

    pub fn lost_record(&self) {
        if self.missed {
            DROPPED_RECORDS.fetch_add(1, Relaxed);
        }
    }

    pub fn lost_binds(&self, count: usize) {
        if self.missed && count != 0 {
            DROPPED_BINDS.fetch_add(count as u64, Relaxed);
        }
    }
}

impl State {
    fn release(&mut self, id: NonZeroU128, writer: Writer) {
        if let Some(parked) = writer.park() {
            self.idle.push((id, parked));
        } else {
            self.total -= 1;
        }
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        if let (Some((pool, id)), Some(writer)) = (self.owner.take(), self.active.take()) {
            if let Ok(mut s) = pool.state.lock() {
                s.release(id, writer);
            }
        }
    }
}
