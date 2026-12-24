//! Only the background worker creates files. Business threads take one
//! nonblocking pass over the prepared writers and keep a warm lease in TLS.
use axile_trace::{ParkedWriter, Writer};
use std::{
    fs, io,
    num::NonZeroU128,
    path::PathBuf,
    sync::{
        atomic::{AtomicU64, Ordering::Relaxed},
        Arc, Condvar, Mutex, OnceLock, RwLock,
    },
    thread::{self, Thread},
    time::Duration,
};
use uuid::Uuid;

const STARTUP_RINGS: usize = 4;
const SPARES: usize = 2;
const PROBE_WARMUP: Duration = Duration::from_millis(30);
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
    failed: bool,
}

struct Pool {
    root: PathBuf,
    pid: u32,
    instance: Uuid,
    single: bool,
    state: Mutex<State>,
    // One of the existing spares has its own lock. Concurrent cold hits
    // may take different rings without spinning or waiting on each other.
    spare: Mutex<Option<Idle>>,
    ready: Condvar,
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
fn configured(single: bool) -> Result<Option<Arc<Pool>>, ()> {
    static CURRENT: RwLock<Option<Arc<Pool>>> = RwLock::new(None);
    let Some(root) = std::env::var_os("AXILE_TRACE_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
    else {
        return Ok(None);
    };
    let pid = std::process::id();
    let matches = |p: &&Arc<Pool>| p.pid == pid && p.root == root;
    // Concurrent first hits on different threads only need the published
    // pool. Reserve exclusive access for installation and process changes.
    let current = CURRENT.try_read().map_err(|_| {
        BUSY.fetch_add(1, Relaxed);
    })?;
    if let Some(pool) = current.as_ref().filter(matches) {
        return Ok(Some(pool.clone()));
    }
    drop(current);
    let mut current = CURRENT.try_write().map_err(|_| {
        BUSY.fetch_add(1, Relaxed);
    })?;
    if let Some(pool) = current.as_ref().filter(matches) {
        return Ok(Some(pool.clone()));
    }
    let pool = Arc::new(Pool {
        root,
        pid,
        instance: Uuid::new_v4(),
        single,
        state: Mutex::default(),
        spare: Mutex::default(),
        ready: Condvar::new(),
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
    fn initial_size(&self) -> usize {
        if self.single {
            1
        } else {
            STARTUP_RINGS
        }
    }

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
        let dir = self.root.join(format!(
            "{}-{}-v4-{stream}",
            self.pid,
            self.instance.simple()
        ));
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
                let Ok(mut s) = self.state.lock() else { return };
                let Ok(mut spare) = self.spare.lock() else {
                    return;
                };
                if spare.is_none() && s.idle.len() >= SPARES {
                    *spare = s.idle.pop();
                }
                if s.total >= STARTUP_RINGS && s.idle.len() + usize::from(spare.is_some()) >= SPARES
                {
                    return;
                }
            }
            match self.allocate() {
                Ok(idle) => {
                    let Ok(mut s) = self.state.lock() else { return };
                    s.idle.push(idle);
                    s.total += 1;
                    s.failed = false;
                    if s.total == self.initial_size() {
                        self.ready.notify_all();
                    }
                    // Disposable script processes need one writer. More
                    // threads can still request a refill on a cold miss.
                    if self.single {
                        return;
                    }
                }
                Err(_) => {
                    ALLOCATION_FAILURES.fetch_add(1, Relaxed);
                    if let Ok(mut s) = self.state.lock() {
                        s.failed = true;
                        self.ready.notify_all();
                    }
                    // Coalesce requests during cooldown. Retry only on demand.
                    thread::sleep(Duration::from_secs(1));
                    return;
                }
            }
        }
    }

    fn checkout(&self) -> Option<Idle> {
        let mut busy = false;
        let mut idle = None;
        if let Ok(mut s) = self.state.try_lock() {
            idle = s.idle.pop();
            if s.idle.len() >= SPARES - 1 || (self.single && idle.is_some()) {
                return idle;
            }
        } else {
            busy = true;
        }
        if idle.is_none() {
            if let Ok(mut spare) = self.spare.try_lock() {
                idle = spare.take();
            } else {
                busy = true;
            }
        }
        if let Some(worker) = self.worker.get() {
            worker.unpark();
        }
        if idle.is_none() {
            (if busy { &BUSY } else { &EMPTY }).fetch_add(1, Relaxed);
        }
        idle
    }
}

pub fn prepare() {
    let _ = configured(false);
}

/// Only for setup in disposable, non-trading validation and script probes.
/// Never wait on a trade, retry, push callback or worker checkout.
pub fn prepare_probe() {
    // A validation worker started its shared pool before reading input.
    // Its first broker calls can run on different threads immediately.
    let Ok(Some(pool)) = configured(true) else {
        return;
    };
    let Ok(state) = pool.state.lock() else {
        return;
    };
    let _ = pool.ready.wait_timeout_while(state, PROBE_WARMUP, |s| {
        s.total < pool.initial_size() && !s.failed
    });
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
            let Some(pool) = configured(false).ok()? else {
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

    /// A one-shot call or an async completion may never use this thread
    /// again. Don't pin the last spare while the next poll is in flight.
    /// An established lease still writes without touching the pool.
    pub fn emit(&mut self, write: impl FnOnce(&mut Writer)) -> bool {
        let fresh = self.active.is_none();
        let Some(writer) = self.writer() else {
            self.lost_record();
            return false;
        };
        write(writer);
        if fresh {
            self.share_if_scarce();
        }
        true
    }

    pub(super) fn share_if_scarce(&mut self) {
        let Some((pool, id)) = &self.owner else {
            return;
        };
        {
            let Ok(mut state) = pool.state.try_lock() else {
                return;
            };
            if state.idle.len() >= SPARES - 1 {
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
        // A child may have no configured directory while its parent does.
        super::operation::lost();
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
