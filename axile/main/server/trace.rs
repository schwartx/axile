//! 周期采集、退出补采和 CLI 共用游标。生产端只搬运原始块，不加载源码映射。
mod index;
mod python;
pub(crate) use python::TraceSite;
use std::path::{Path, PathBuf};
use std::{fs, time::Duration};

use anyhow::{ensure, Result};
use axile_trace::Reader;
use pyo3::prelude::*;
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};

use super::App;

const SCHEMA: &str = "
PRAGMA journal_mode=WAL;
CREATE TABLE IF NOT EXISTS stream(name TEXT PRIMARY KEY, cursor INTEGER NOT NULL, map TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS chunk(stream TEXT, pos INTEGER, data BLOB NOT NULL, PRIMARY KEY(stream,pos));
CREATE TABLE IF NOT EXISTS record(id INTEGER PRIMARY KEY, run TEXT, ts INTEGER, stream TEXT, pos INTEGER,
    context INTEGER, state TEXT, evidence TEXT, UNIQUE(stream,context));
CREATE INDEX IF NOT EXISTS timeline ON record(run,ts,id);
CREATE TABLE IF NOT EXISTS link(record INTEGER,symbol TEXT,order_id TEXT);
CREATE INDEX IF NOT EXISTS lookup ON link(record,symbol,order_id);";

fn collect_stream(db: &mut Connection, dir: &Path, name: &str) -> Result<()> {
    // CLI 可能与服务同时补采，读游标前先在独立的 Trace 库上取得写锁。
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let pos: u64 = tx
        .query_row("SELECT cursor FROM stream WHERE name=?", [name], |row| {
            row.get(0)
        })
        .optional()?
        .unwrap_or(0);
    let mut reader = Reader::open(dir.join("events.ring"))?;
    reader.resume(pos)?;
    let mut data = reader.magic().to_vec();
    if reader.drain(&mut data)? == 0 {
        return Ok(());
    }
    // 兼容旧库的 NOT NULL 列。保留旧流已有的映射，不写入新映射。
    tx.execute(
        "INSERT INTO stream VALUES(?,?,'') ON CONFLICT(name) DO UPDATE SET cursor=excluded.cursor",
        params![name, reader.position()],
    )?;
    index::add(&tx, name, pos, &data)?;
    if reader.magic() == axile_trace::MAGIC4 {
        let compressed = axile_trace::compress(&data)?;
        if compressed.len() < data.len() {
            data = compressed;
        }
    }
    tx.execute("INSERT INTO chunk VALUES(?,?,?)", params![name, pos, data])?;
    tx.commit()?;
    Ok(())
}

fn archive(root: &Path, pid: Option<i64>) -> Result<()> {
    let meta = fs::symlink_metadata(root)?;
    ensure!(
        root.is_absolute() && meta.is_dir(),
        "Trace 目录必须是私有绝对目录"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        ensure!(
            meta.permissions().mode() & 0o077 == 0,
            "Trace 目录必须是私有绝对目录"
        );
    }
    let mut database = None;
    let mut failure = None;
    let prefix = pid.map(|pid| format!("{pid}-")).unwrap_or_default();
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if !name.starts_with(&prefix)
            || !entry.file_type()?.is_dir()
            || !entry
                .path()
                .join("events.ring")
                .symlink_metadata()
                .is_ok_and(|m| m.is_file())
        {
            continue;
        }
        // 没有写入端时不创建数据库。
        let db = match &mut database {
            Some(db) => db,
            None => {
                let mut db = Connection::open(root.join("trace.sqlite3"))?;
                db.execute_batch(SCHEMA)?;
                index::init(&mut db)?;
                database.insert(db)
            }
        };
        if let Err(error) = collect_stream(db, &entry.path(), name) {
            eprintln!("Trace 流不可读 {name}: {error}");
            failure = Some(error);
        }
    }
    failure.map_or(Ok(()), Err)
}

pub(super) async fn watch(app: App) {
    loop {
        tokio::select! {
            _ = app.stop.cancelled() => break,
            _ = tokio::time::sleep(Duration::from_secs(1)) => collect(&app, None).await,
        }
    }
    collect(&app, None).await;
}

pub(super) async fn collect(app: &App, pid: Option<i64>) {
    let Some(root) = app.config["trace_root"].as_str().map(PathBuf::from) else {
        return;
    };
    match tokio::task::spawn_blocking(move || archive(&root, pid)).await {
        Ok(Ok(())) => {}
        Ok(Err(error)) => eprintln!("Trace 采集失败 pid={pid:?}: {error}"),
        Err(error) => eprintln!("Trace 采集任务失败 pid={pid:?}: {error}"),
    }
}

#[pyfunction]
#[pyo3(signature = (root, pid=None))]
pub(crate) fn trace_collect(py: Python<'_>, root: PathBuf, pid: Option<i64>) -> PyResult<()> {
    py.detach(|| archive(&root, pid))
        .map_err(|e| pyo3::exceptions::PyRuntimeError::new_err(e.to_string()))
}

/// All files in a download use a single read snapshot, independent of concurrent rollover.
pub(super) fn snapshot(root: &Path) -> Result<Option<Connection>> {
    let path = root.join("trace.sqlite3");
    if !path.try_exists()? {
        return Ok(None);
    }
    let db = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    db.execute_batch("BEGIN")?;
    Ok(index::ready(&db)?.then_some(db))
}

pub(super) struct Selection {
    pub chunks: Vec<(String, i64)>,
    legs: std::collections::HashMap<String, std::collections::HashSet<i64>>,
    pub uncertain: bool,
    pub evicted: bool,
    pub missing: usize,
}

impl Selection {
    pub fn load(db: &Connection, account: i64, run: &str, limit: usize) -> Result<Self> {
        let mut result = Self {
            chunks: Vec::new(),
            legs: Default::default(),
            missing: 0,
            uncertain: false,
            evicted: false,
        };
        let mut owners =
            db.prepare("SELECT instance,leg,evicted FROM trace_owner WHERE account=? AND run=?")?;
        let mut chunks=db.prepare("SELECT stream,pos FROM trace_leg WHERE instance=?1 AND leg=?2
            UNION ALL SELECT s.stream,s.pos FROM trace_bind b LEFT JOIN trace_source s ON s.ref=b.ref
            WHERE b.instance=?1 AND b.leg=?2")?;
        let mut seen = std::collections::BTreeSet::new();
        let mut n = 0;
        let mut rows = owners.query(params![account, run])?;
        while let Some(row) = rows.next()? {
            let instance: String = row.get(0)?;
            let leg: i64 = row.get(1)?;
            result.evicted |= row.get::<_, bool>(2)?;
            let mut links = chunks.query(params![instance, leg])?;
            while let Some(link) = links.next()? {
                if let Some(stream) = link.get::<_, Option<String>>(0)? {
                    seen.insert((stream, link.get(1)?));
                } else {
                    result.missing += 1;
                }
                ensure!(
                    seen.len() + result.missing <= limit,
                    "Trace selection too large"
                );
            }
            result.legs.entry(instance).or_default().insert(leg);
            n += 1;
            ensure!(n <= limit, "Trace selection too large");
        }
        // Unbound rows cannot be assigned to a particular run. Report uncertainty without copying them.
        for scope in result.legs.keys() {
            result.uncertain |= db.query_row(
                "SELECT EXISTS(SELECT 1 FROM trace_gap WHERE instance=?1)
                OR EXISTS(SELECT 1 FROM trace_source s WHERE s.instance=?1 AND NOT EXISTS(
                    SELECT 1 FROM trace_bind b WHERE b.ref=s.ref AND b.instance=s.instance))",
                [scope],
                |r| r.get::<_, bool>(0),
            )?;
        }
        result.chunks = seen.into_iter().collect();
        Ok(result)
    }

    // Only copy selected rows. An unrelated order can share the same ring and chunk.
    pub fn extract(
        &self,
        db: &Connection,
        stream: &str,
        pos: i64,
        missing: &mut usize,
    ) -> Result<Vec<u8>> {
        use axile_trace::Envelope;
        let mut output = Vec::new();
        let scope =
            index::instance(stream).ok_or_else(|| anyhow::anyhow!("invalid trace stream"))?;
        let Some(legs) = self.legs.get(scope) else {
            *missing += 1;
            return Ok(output);
        };
        let mut query = db.prepare_cached("SELECT data FROM chunk WHERE stream=? AND pos=?")?;
        let mut rows = query.query(params![stream, pos])?;
        let row = rows.next()?.ok_or(rusqlite::Error::QueryReturnedNoRows)?;
        let data = axile_trace::unpack(row.get_ref(0)?.as_blob()?)?;
        for (raw, info) in axile_trace::envelopes(&data)? {
            match info? {
                Envelope::Table => output.extend(raw),
                Envelope::Leg(leg, _) if legs.contains(&(leg as i64)) => output.extend(raw),
                Envelope::Pending(id) => {
                    let mut lookup =
                        db.prepare_cached("SELECT leg,raw,instance FROM trace_bind WHERE ref=?")?;
                    let mut bindings = lookup.query([id.to_be_bytes()])?;
                    let mut matched = None;
                    let mut count = 0;
                    while let Some(binding) = bindings.next()? {
                        count += 1;
                        let leg: i64 = binding.get(0)?;
                        if binding.get::<_, Option<String>>(2)?.as_deref() == Some(scope)
                            && legs.contains(&leg)
                        {
                            matched = Some(binding.get::<_, Vec<u8>>(1)?);
                        }
                    }
                    if let Some(bind) = matched {
                        if count == 1 {
                            output.extend(raw);
                            output.extend(bind);
                        } else {
                            *missing += 1;
                        }
                    }
                }
                _ => {}
            }
        }
        Ok(output)
    }
}

#[pyfunction]
pub(crate) fn trace_stats() -> std::collections::HashMap<&'static str, u64> {
    crate::runtime::trace::stats().into_iter().collect()
}

#[pyfunction]
pub(crate) fn trace_warmup() {
    crate::runtime::trace::prepare();
}
