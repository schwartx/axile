//! 进程内共享 SQLite 空闲连接；业务入口只能打开已有文件。

use std::ops::{Deref, DerefMut};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicPtr, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use rusqlite::{Connection, OpenFlags};

use crate::error::AnalysisError;

const MAX_IDLE: usize = 8;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Mode {
    Reader,
    Writer(bool),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct FileIdentity {
    device: u64,
    file: u128,
}

#[cfg(unix)]
fn file_identity(path: &Path) -> std::io::Result<FileIdentity> {
    use std::os::unix::fs::MetadataExt;

    let metadata = std::fs::metadata(path)?;
    Ok(FileIdentity {
        device: metadata.dev(),
        file: u128::from(metadata.ino()),
    })
}

#[cfg(windows)]
fn file_identity(path: &Path) -> std::io::Result<FileIdentity> {
    use std::ffi::c_void;
    use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};

    #[repr(C)]
    #[derive(Default)]
    struct FileIdInfo {
        volume_serial_number: u64,
        file_id: [u8; 16],
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetFileInformationByHandleEx(
            handle: *mut c_void,
            information_class: i32,
            information: *mut FileIdInfo,
            size: u32,
        ) -> i32;
    }

    let file = std::fs::OpenOptions::new().access_mode(0).open(path)?;
    let mut info = FileIdInfo::default();
    // SAFETY: the live handle and writable repr(C) buffer match FILE_ID_INFO.
    let success = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            18, // FileIdInfo uses the full 128-bit ID, including on ReFS.
            &mut info,
            std::mem::size_of::<FileIdInfo>() as u32,
        )
    };
    if success == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(FileIdentity {
        device: info.volume_serial_number,
        file: u128::from_le_bytes(info.file_id),
    })
}

#[derive(Debug)]
struct Session {
    database: PathBuf,
    identity: FileIdentity,
    mode: Mode,
    epoch: u64,
    connection: Connection,
}

#[derive(Debug, Default)]
struct State {
    idle: Vec<Session>,
    trades: std::collections::HashMap<(PathBuf, i64), std::sync::Weak<crate::TradeSender>>,
    epoch: u64,
}

#[derive(Debug)]
struct Registry {
    pid: u32,
    state: Mutex<State>,
}

static REGISTRY: AtomicPtr<Registry> = AtomicPtr::new(std::ptr::null_mut());

fn registry() -> &'static Registry {
    loop {
        let pointer = REGISTRY.load(Ordering::Acquire);
        if !pointer.is_null() {
            // Registries live until process exit; fork children never lock or close inherited ones.
            let current = unsafe { &*pointer };
            if current.pid == std::process::id() {
                return current;
            }
        }
        let fresh = Box::into_raw(Box::new(Registry {
            pid: std::process::id(),
            state: Mutex::new(State::default()),
        }));
        if REGISTRY
            .compare_exchange(pointer, fresh, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            return unsafe { &*fresh };
        }
        // Only this unpublished, empty registry is reclaimed.
        unsafe { drop(Box::from_raw(fresh)) };
    }
}

impl Registry {
    fn lock(&self) -> Result<MutexGuard<'_, State>, AnalysisError> {
        self.state
            .lock()
            .map_err(|_| AnalysisError::new("DATABASE_LOCK", "connection registry mutex poisoned"))
    }
}

impl State {
    fn invalidate(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
        self.idle.clear();
    }
}

/// 一次业务操作独占一条连接；结束后只归还无快照、附库和临时对象的连接。
#[derive(Debug)]
pub(crate) struct ConnectionLease {
    #[cfg(feature = "runtime")]
    changes: Option<crate::changes::Changes>,
    session: Option<Session>,
    registry: &'static Registry,
}

impl Deref for ConnectionLease {
    type Target = Connection;

    fn deref(&self) -> &Self::Target {
        &self.session.as_ref().expect("leased connection").connection
    }
}

impl DerefMut for ConnectionLease {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.session.as_mut().expect("leased connection").connection
    }
}

fn clean(connection: &Connection) -> bool {
    connection.progress_handler(0, None::<fn() -> bool>);
    if !connection.is_autocommit() && connection.execute_batch("ROLLBACK;").is_err() {
        return false;
    }
    connection
        .prepare_cached(
            "SELECT NOT EXISTS(SELECT 1 FROM pragma_database_list WHERE name NOT IN ('main', 'temp'))
                AND NOT EXISTS(SELECT 1 FROM sqlite_temp_schema)",
        )
        .and_then(|mut statement| statement.query_row([], |row| row.get::<_, bool>(0)))
        .unwrap_or(false)
}

impl Drop for ConnectionLease {
    fn drop(&mut self) {
        let Some(session) = self.session.take() else {
            return;
        };
        if self.registry.pid != std::process::id() {
            std::mem::forget(session);
            return;
        }
        if !clean(&session.connection)
            || file_identity(&session.database).ok() != Some(session.identity)
        {
            return;
        }
        #[cfg(feature = "runtime")]
        if let Some(changes) = self.changes.take() {
            changes.publish(&session.connection);
        }
        if let Ok(mut state) = self.registry.lock() {
            if state.epoch != session.epoch {
                return;
            }
            let evicted = (state.idle.len() == MAX_IDLE).then(|| state.idle.remove(0));
            state.idle.push(session);
            drop(state);
            drop(evicted);
        }
    }
}

/// 迁移及显式关闭前后统一清空最多八条缓存；活动操作仍由 SQLite 保持事务语义。
pub(crate) struct MigrationGuard {
    registry: &'static Registry,
}

impl Drop for MigrationGuard {
    fn drop(&mut self) {
        if self.registry.pid != std::process::id() {
            return;
        }
        if let Ok(mut state) = self.registry.lock() {
            state.invalidate();
        }
    }
}

fn database_path(database: &Path) -> Result<PathBuf, AnalysisError> {
    if database.as_os_str().is_empty() || database == Path::new(":memory:") {
        return Err(AnalysisError::new(
            "DATABASE_OPEN",
            "A file-backed SQLite database is required",
        ));
    }
    database
        .canonicalize()
        .or_else(|error| {
            if error.kind() != std::io::ErrorKind::NotFound {
                return Err(error);
            }
            let parent = database
                .parent()
                .filter(|path| !path.as_os_str().is_empty());
            let parent = parent.unwrap_or_else(|| Path::new(".")).canonicalize()?;
            database
                .file_name()
                .map(|name| parent.join(name))
                .ok_or(error)
        })
        .map_err(|error| AnalysisError::caused_by("DATABASE_OPEN", error))
}

impl Registry {
    fn migration_guard(&'static self, database: &Path) -> Result<MigrationGuard, AnalysisError> {
        database_path(database)?;
        self.lock()?.invalidate();
        Ok(MigrationGuard { registry: self })
    }
}

pub(crate) fn migration_guard(database: &Path) -> Result<MigrationGuard, AnalysisError> {
    registry().migration_guard(database)
}

pub(crate) fn register_trades(
    path: &Path,
    account: i64,
    sender: &std::sync::Arc<crate::TradeSender>,
) -> Result<(), AnalysisError> {
    let key = (database_path(path)?, account);
    let mut state = registry().lock()?;
    state.trades.retain(|_, feed| feed.strong_count() > 0);
    if state.trades.contains_key(&key) {
        return Err(AnalysisError::new("ACCOUNT_TRADES", "账户成交写入已启动"));
    }
    state.trades.insert(key, std::sync::Arc::downgrade(sender));
    Ok(())
}

/// 先等已接收的成交提交，再获取 SQLite 写锁构建终态通知。
pub(crate) fn await_trades(path: &Path, account: i64) -> Result<(), AnalysisError> {
    let key = (database_path(path)?, account);
    let sender = registry()
        .lock()?
        .trades
        .get(&key)
        .and_then(std::sync::Weak::upgrade);
    if let Some(sender) = sender {
        let (ack, committed) = std::sync::mpsc::channel();
        sender
            .send((Vec::new(), Some(ack)))
            .map_err(|_| AnalysisError::new("ACCOUNT_TRADES", "账户成交写入已退出"))?;
        drop(sender);
        committed
            .recv_timeout(Duration::from_secs(30))
            .map_err(|e| AnalysisError::caused_by("ACCOUNT_TRADES", e))?;
    }
    Ok(())
}

fn config(error: rusqlite::Error) -> AnalysisError {
    AnalysisError::caused_by("DATABASE_CONFIG", error)
}

fn open(database: &Path, flags: OpenFlags) -> Result<Connection, AnalysisError> {
    if database.as_os_str().is_empty() || database == Path::new(":memory:") {
        return Err(AnalysisError::new(
            "DATABASE_OPEN",
            "A file-backed SQLite database is required",
        ));
    }
    // 不传 CREATE，路径错误不能悄悄生成空业务库。
    let connection = Connection::open_with_flags(database, flags | OpenFlags::SQLITE_OPEN_NO_MUTEX)
        .map_err(|error| AnalysisError::caused_by("DATABASE_OPEN", error))?;
    connection
        .busy_timeout(Duration::from_secs(30))
        .map_err(config)?;
    crate::calendar::register_time_function(&connection).map_err(config)?;
    crate::analysis::settlement::register_trade_key(&connection).map_err(config)?;
    connection
        .execute_batch(
            "PRAGMA cache_size=-4096;
             PRAGMA mmap_size=0;
             PRAGMA temp_store=FILE;",
        )
        .map_err(config)?;
    Ok(connection)
}

fn reader(database: &Path) -> Result<Connection, AnalysisError> {
    let connection = open(database, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    connection
        .execute_batch("PRAGMA query_only=ON; PRAGMA foreign_keys=ON;")
        .map_err(config)?;
    Ok(connection)
}

fn writer(database: &Path, foreign_keys: bool) -> Result<Connection, AnalysisError> {
    let connection = open(database, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    let mode: String = connection
        .query_row("PRAGMA journal_mode=WAL;", [], |row| row.get(0))
        .map_err(config)?;
    if !mode.eq_ignore_ascii_case("wal") {
        return Err(AnalysisError::new(
            "DATABASE_CONFIG",
            format!("WAL journal mode is required, got {mode}"),
        ));
    }
    // 执行事实与审计写入同一连接，保留常用子表语句，避免每次执行重复编译。
    connection.set_prepared_statement_cache_capacity(32);
    connection
        .execute_batch("PRAGMA synchronous=FULL;")
        .map_err(config)?;
    // 事实终态替换需要删除 RESTRICT 引用行，沿用原有 OFF；其他写入保留 ON。
    connection
        .pragma_update(None, "foreign_keys", foreign_keys)
        .map_err(config)?;
    Ok(connection)
}

impl Registry {
    fn checkout(
        &'static self,
        database: &Path,
        mode: Mode,
    ) -> Result<ConnectionLease, AnalysisError> {
        let database = database_path(database)?;
        let registry = self;
        let identity = match file_identity(&database) {
            Ok(identity) => identity,
            Err(error) => {
                registry
                    .lock()?
                    .idle
                    .retain(|session| session.database != database);
                return Err(AnalysisError::caused_by("DATABASE_OPEN", error));
            }
        };
        let mut state = registry.lock()?;
        state
            .idle
            .retain(|session| session.database != database || session.identity == identity);
        let epoch = state.epoch;
        let session = state
            .idle
            .iter()
            .position(|session| {
                session.database == database && session.mode == mode && session.epoch == epoch
            })
            .map(|index| state.idle.swap_remove(index));
        drop(state);
        let session = match session {
            Some(session) => session,
            None => Session {
                connection: match mode {
                    Mode::Reader => reader(&database)?,
                    Mode::Writer(foreign_keys) => writer(&database, foreign_keys)?,
                },
                database,
                identity,
                mode,
                epoch,
            },
        };
        if file_identity(&session.database).ok() != Some(identity) {
            return Err(AnalysisError::new(
                "DATABASE_OPEN",
                "database changed while opening",
            ));
        }
        Ok(ConnectionLease {
            #[cfg(feature = "runtime")]
            changes: match mode {
                Mode::Writer(_) => {
                    crate::changes::Changes::attach(&session.connection, &session.database)
                }
                Mode::Reader => None,
            },
            session: Some(session),
            registry,
        })
    }
}

pub(crate) fn open_reader(database: &Path) -> Result<ConnectionLease, AnalysisError> {
    registry().checkout(database, Mode::Reader)
}

pub(crate) fn open_writer(
    database: &Path,
    foreign_keys: bool,
) -> Result<ConnectionLease, AnalysisError> {
    registry().checkout(database, Mode::Writer(foreign_keys))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn value(connection: &Connection) -> i64 {
        connection
            .query_row("SELECT value FROM entries", [], |row| row.get(0))
            .unwrap()
    }

    #[test]
    fn returned_connections_end_snapshots_and_roll_back_unfinished_writes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("storage.sqlite");
        Connection::open(&path)
            .unwrap()
            .execute_batch("CREATE TABLE entries(value INTEGER); INSERT INTO entries VALUES(1);")
            .unwrap();
        let writer = open_writer(&path, true).unwrap();
        let reader = open_reader(&path).unwrap();
        reader.execute_batch("BEGIN").unwrap();
        assert_eq!(value(&reader), 1);
        writer.execute("UPDATE entries SET value=2", []).unwrap();
        assert_eq!(value(&reader), 1);
        drop(reader);
        assert_eq!(value(&open_reader(&path).unwrap()), 2);
        writer
            .execute_batch("BEGIN IMMEDIATE; UPDATE entries SET value=3;")
            .unwrap();
        drop(writer);
        assert_eq!(value(&open_writer(&path, true).unwrap()), 2);
    }

    #[cfg(unix)]
    #[test]
    fn replaced_files_never_reuse_old_handles() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("storage.sqlite");
        let replacement = dir.path().join("replacement.sqlite");
        for (file, amount) in [(&path, 1), (&replacement, 2)] {
            let db = Connection::open(file).unwrap();
            db.execute("CREATE TABLE entries(value INTEGER)", [])
                .unwrap();
            db.execute("INSERT INTO entries VALUES(?1)", [amount])
                .unwrap();
        }
        assert_eq!(value(&open_reader(&path).unwrap()), 1);
        std::fs::rename(replacement, &path).unwrap();
        assert_eq!(value(&open_reader(&path).unwrap()), 2);
        std::fs::remove_file(&path).unwrap();
        assert!(open_reader(&path).is_err());
    }
}
