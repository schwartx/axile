//! 周期采集、退出补采和 CLI 共用游标。采集只分离归属与原始记录，不读取映射。
mod api;
pub(super) use api::{request_scope, routes, Catalog};
use axile_trace::decoder::wire::{COMPLETE, CONTEXT_OWNER, INCOMPLETE, OWNER};
pub(super) use index::instance;
mod index;
mod python;
pub(crate) use python::{TraceOperation, TraceSite};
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
";

fn collect_stream(db: &mut Connection, dir: &Path, name: &str) -> Result<()> {
    // CLI 可能与服务同时补采，读游标前先在独立的 Trace 库上取得写锁。
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let pos: u64 = tx
        .query_row("SELECT cursor FROM stream WHERE name=?", [name], |row| {
            row.get(0)
        })
        .optional()?
        .unwrap_or(0);
    let mut reader = match Reader::open(dir.join("events.ring")) {
        Ok(reader) => reader,
        // A concurrent PID drain may have committed and retired this Ring
        // while the periodic scanner was waiting for the SQLite writer lock.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    reader.resume(pos)?;
    let mut data = reader.magic().to_vec();
    let wrote = reader.drain(&mut data)?;
    if wrote != 0 {
        // 兼容旧库的 NOT NULL 列。保留旧流已有的映射，不写入新映射。
        tx.execute(
        "INSERT INTO stream VALUES(?,?,'') ON CONFLICT(name) DO UPDATE SET cursor=excluded.cursor",
        params![name, reader.position()],
    )?;
        index::add(&tx, name, pos, &mut data)?;
        {
            let compressed = axile_trace::compress(&data)?;
            if compressed.len() < data.len() {
                data = compressed;
            }
        }
        tx.execute("INSERT INTO chunk VALUES(?,?,?)", params![name, pos, data])?;
        tx.execute(
            "INSERT INTO trace_chunk(stream,pos,collected,size) VALUES(?,?,unixepoch(),?)",
            params![name, pos, data.len()],
        )?;
    }
    let retired = reader.retired();
    drop(reader);
    tx.commit()?;
    if retired {
        // Never follow a user path, remove only the generated Ring after a committed final capture.
        match fs::remove_file(dir.join("events.ring")) {
            Ok(()) => (),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            Err(e) => return Err(e.into()),
        }
        let _ = fs::remove_dir(dir);
        db.execute("DELETE FROM stream WHERE name=?", [name])?;
    }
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
        if index::instance(name).is_none()
            || !name.starts_with(&prefix)
            || !entry.file_type().is_ok_and(|kind| kind.is_dir())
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
            eprintln!("Trace 流不可读 {name}");
            failure = Some(error);
        }
    }
    if pid.is_none() {
        let path = root.join("trace.sqlite3");
        if database.is_none() && path.is_file() {
            let db = Connection::open(path)?;
            if index::ready(&db)? {
                database = Some(db);
            }
        }
        if let Some(db) = database.as_mut() {
            index::prune(db)?;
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
        Ok(Err(_)) => eprintln!("Trace 采集失败 pid={pid:?}"),
        Err(_) => eprintln!("Trace 采集任务失败 pid={pid:?}"),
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
    revision: String,
    legs: std::collections::HashMap<String, std::collections::HashSet<i64>>,
    contexts: std::collections::HashMap<String, std::collections::HashSet<i64>>,
    pub pending: bool,
    pub lost: bool,
    pub uncertain: bool,
    pub evicted: bool,
    pub missing: usize,
}

impl Selection {
    pub fn load(db: &Connection, account: i64, run: &str, limit: usize) -> Result<Self> {
        let mut result = Self {
            chunks: Vec::new(),
            revision: String::new(),
            legs: Default::default(),
            contexts: Default::default(),
            missing: 0,
            uncertain: false,
            pending: false,
            lost: false,
            evicted: db.query_row(
                "SELECT EXISTS(SELECT 1 FROM trace_expired WHERE account=? AND run=?)",
                params![account, run],
                |r| r.get(0),
            )?,
        };
        // Use the v4 chunk index as an admission boundary. Earlier versions of
        // the archive may contain the same run id and even a trace_owner table.
        let mut q=db.prepare("
            SELECT 0,o.instance,o.ctx,o.evicted,o.state,c.seq,c.stream,c.pos
                FROM trace_context o
                JOIN trace_part p USING(instance,ctx)
                JOIN trace_chunk c USING(stream,pos)
                WHERE o.account=?1 AND o.run=?2
            UNION ALL
            SELECT 1,o.instance,o.leg,o.evicted,1,c.seq,c.stream,c.pos
                FROM trace_owner o
                JOIN trace_leg l USING(instance,leg)
                JOIN trace_chunk c USING(stream,pos)
                WHERE o.account=?1 AND o.run=?2
            UNION ALL
            SELECT 1,o.instance,o.leg,o.evicted,1,c.seq,c.stream,c.pos
                FROM trace_owner o
                JOIN trace_bind b USING(instance,leg)
                LEFT JOIN trace_source s ON s.ref=b.ref AND s.instance=o.instance
                LEFT JOIN trace_chunk c ON c.stream=s.stream AND c.pos=s.pos
                WHERE o.account=?1 AND o.run=?2 AND
                    (c.seq IS NOT NULL OR EXISTS(SELECT 1 FROM trace_chunk x WHERE x.stream=b.stream AND x.pos=b.pos)) ORDER BY 6,1,2,3")?;
        let mut rows = q.query(params![account, run])?;
        let mut seen = std::collections::BTreeMap::new();
        use sha2::{Digest, Sha256};
        let mut revision = Sha256::new();
        revision.update(account.to_le_bytes());
        revision.update(run.as_bytes());
        let mut count = 0;
        while let Some(row) = rows.next()? {
            let leg: bool = row.get(0)?;
            let instance: String = row.get(1)?;
            let key: i64 = row.get(2)?;
            revision.update(instance.as_bytes());
            revision.update(key.to_le_bytes());
            revision.update([u8::from(leg)]);
            revision.update(
                row.get::<_, Option<i64>>(5)?
                    .unwrap_or_default()
                    .to_le_bytes(),
            );
            result.evicted |= row.get::<_, bool>(3)?;
            match row.get::<_, i64>(4)? {
                0 => result.pending = true,
                index::CLOSED => (),
                _ => result.lost = true,
            }
            if let Some(seq) = row.get::<_, Option<i64>>(5)? {
                seen.insert(seq, (row.get(6)?, row.get(7)?));
            } else {
                result.missing += 1;
            }
            let owners = if leg {
                &mut result.legs
            } else {
                &mut result.contexts
            };
            if owners.entry(instance).or_default().insert(key) {
                count += 1;
            }
            ensure!(
                seen.len() + result.missing <= limit && count <= limit,
                "Trace selection too large"
            );
        }
        for scope in result.legs.keys().chain(result.contexts.keys()) {
            result.uncertain |= db.query_row(
                "SELECT EXISTS(SELECT 1 FROM trace_gap WHERE instance=?1)
                OR (?2 AND EXISTS(SELECT 1 FROM trace_source s WHERE s.instance=?1 AND NOT EXISTS(
                    SELECT 1 FROM trace_bind b WHERE b.ref=s.ref AND b.instance=s.instance)))",
                params![scope, result.legs.contains_key(scope)],
                |r| r.get::<_, bool>(0),
            )?;
        }
        revision.update([
            result.pending as u8,
            result.lost as u8,
            result.evicted as u8,
            result.uncertain as u8,
        ]);
        result.revision = format!("{:x}", revision.finalize());
        result.chunks = seen.into_values().collect();
        Ok(result)
    }

    // Only copy selected rows. An unrelated order can share the same ring and chunk.
    pub fn extract(
        &self,
        db: &Connection,
        stream: &str,
        pos: i64,
        missing: &mut usize,
        catalog: &mut Catalog,
        summary: bool,
    ) -> Result<Vec<u8>> {
        use axile_trace::Envelope;
        let mut output = axile_trace::MAGIC4.to_vec();
        let scope =
            index::instance(stream).ok_or_else(|| anyhow::anyhow!("invalid trace stream"))?;
        let legs = self.legs.get(scope);
        let contexts = self.contexts.get(scope);
        let mut query = db.prepare_cached("SELECT data FROM chunk WHERE stream=? AND pos=?")?;
        let mut rows = query.query(params![stream, pos])?;
        let row = rows.next()?.ok_or(rusqlite::Error::QueryReturnedNoRows)?;
        let data = axile_trace::unpack(row.get_ref(0)?.as_blob()?)?;
        for (raw, info) in axile_trace::envelopes(&data)? {
            match info? {
                Envelope::Table => output.extend(raw),
                Envelope::Leg(leg, events)
                    if legs.is_some_and(|ids| ids.contains(&(leg as i64)))
                        && !events.starts_with(&[OWNER]) =>
                {
                    output.extend(raw)
                }
                Envelope::Context(ctx, events)
                    if contexts.is_some_and(|ids| ids.contains(&(ctx as i64)))
                        && !matches!(
                            events.first(),
                            Some(&CONTEXT_OWNER | &COMPLETE | &INCOMPLETE)
                        ) =>
                {
                    output.extend(raw)
                }
                Envelope::Pending(id) if legs.is_some() => {
                    let mut lookup =
                        db.prepare_cached("SELECT b.leg,b.raw,b.instance FROM trace_bind b
                            JOIN trace_source s ON s.ref=b.ref WHERE b.ref=? AND s.stream=? AND s.pos=? AND s.instance=?")?;
                    let mut bindings =
                        lookup.query(params![id.to_be_bytes(), stream, pos, scope])?;
                    let mut matched = None;
                    let mut count = 0;
                    while let Some(binding) = bindings.next()? {
                        count += 1;
                        let leg: i64 = binding.get(0)?;
                        if binding.get::<_, Option<String>>(2)?.as_deref() == Some(scope)
                            && legs.is_some_and(|ids| ids.contains(&leg))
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
        Ok(catalog.project(&output, summary)?)
    }
}

#[pyfunction]
pub(crate) fn trace_stats() -> std::collections::HashMap<&'static str, u64> {
    crate::runtime::trace::stats().into_iter().collect()
}

#[pyfunction]
#[pyo3(signature = (*, probe=false))]
pub(crate) fn trace_warmup(probe: bool) {
    if probe {
        crate::runtime::trace::prepare_probe();
    } else {
        crate::runtime::trace::prepare();
    }
}

#[pyfunction]
pub(crate) fn trace_build() -> (&'static str, bool) {
    (crate::runtime::trace::BUILD, cfg!(debug_assertions))
}
