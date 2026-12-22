//! 退出采集和独立补采共用游标。原始块、构建映射和查询索引在同一事务提交。
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::{fs, io};

use anyhow::{ensure, Result};
use axile_trace::{Reader, MAGIC};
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

type Event = (String, Option<String>);

fn index(
    db: &Connection,
    stream: &str,
    pos: u64,
    context: Option<i64>,
    state: &str,
    events: &[Event],
) -> Result<()> {
    let mut run = None;
    let mut ts = None;
    let mut symbol = "";
    let mut links = HashSet::new();
    for (site, text) in events {
        let (Some(key), Some(value)) = (site.strip_prefix("engine\tboundary\t"), text.as_deref())
        else {
            continue;
        };
        match key {
            "RUN" => run = Some(value),
            "TS" => ts = Some(value),
            "TICKET" => symbol = "",
            "SYMBOL" => {
                symbol = value;
                if !symbol.is_empty() {
                    links.insert((symbol, ""));
                }
            }
            "ORDER" => {
                links.insert((symbol, value));
            }
            _ => {}
        }
    }
    db.prepare_cached(
        "INSERT INTO record(run,ts,stream,pos,context,state,evidence) VALUES(?,?,?,?,?,?,?)",
    )?
    .execute(params![
        run,
        ts,
        stream,
        pos,
        context,
        state,
        serde_json::to_string(events)?
    ])?;
    let id = db.last_insert_rowid();
    let mut link = db.prepare_cached("INSERT INTO link VALUES(?,?,?)")?;
    for (symbol, order) in links {
        link.execute(params![id, symbol, order])?;
    }
    Ok(())
}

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
    let mut data = MAGIC.to_vec();
    if reader.drain(&mut data)? == 0 {
        return Ok(());
    }
    let map = fs::read_to_string(dir.join("map.tsv"))?;
    tx.execute(
        "INSERT INTO stream VALUES(?,?,?) ON CONFLICT(name) DO UPDATE SET cursor=excluded.cursor",
        params![name, reader.position(), map],
    )?;
    tx.execute("INSERT INTO chunk VALUES(?,?,?)", params![name, pos, data])?;
    let mut context = None;
    let mut events = Vec::new();
    axile_trace::visit(&data, &map, |site, text| {
        if let Some(id) = site.strip_prefix("context=") {
            context = Some(id.parse().map_err(io::Error::other)?);
        } else if matches!(site, "END" | "PANIC" | "GAP") {
            index(&tx, name, pos, context.take(), site, &events).map_err(io::Error::other)?;
            events.clear();
        } else {
            events.push((site.to_owned(), text.map(str::to_owned)));
        }
        Ok(())
    })?;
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
    let mut db = Connection::open(root.join("trace.sqlite3"))?;
    db.execute_batch(SCHEMA)?;
    let prefix = pid.map(|pid| format!("{pid}-")).unwrap_or_default();
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if !name.starts_with(&prefix)
            || !entry.file_type()?.is_dir()
            || !entry.path().join("map.tsv").is_file()
        {
            continue;
        }
        if let Err(error) = collect_stream(&mut db, &entry.path(), name) {
            if error
                .downcast_ref::<io::Error>()
                .is_none_or(|e| e.kind() == io::ErrorKind::Other)
            {
                return Err(error);
            }
            eprintln!("Trace 流不可读 {name}: {error}");
        }
    }
    Ok(())
}

pub(super) async fn collect(app: &App, pid: i64) {
    let Some(root) = app.config["trace_root"].as_str().map(PathBuf::from) else {
        return;
    };
    match tokio::task::spawn_blocking(move || archive(&root, Some(pid))).await {
        Ok(Ok(())) => {}
        Ok(Err(error)) => eprintln!("Trace 采集失败 pid={pid}: {error}"),
        Err(error) => eprintln!("Trace 采集任务失败 pid={pid}: {error}"),
    }
}

#[pyfunction]
#[pyo3(signature = (root, pid=None))]
pub(crate) fn trace_collect(py: Python<'_>, root: PathBuf, pid: Option<i64>) -> PyResult<()> {
    py.detach(|| archive(&root, pid))
        .map_err(|e| pyo3::exceptions::PyRuntimeError::new_err(e.to_string()))
}
