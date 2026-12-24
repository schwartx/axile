//! 稀疏索引只保留挂起引用、原始 Bind、执行腿归属和每块不同的 leg。
use std::collections::HashSet;

use anyhow::Result;
use axile_trace::Envelope;
use rusqlite::{params, Connection, TransactionBehavior};

const INDEX: &str = "
CREATE TABLE IF NOT EXISTS trace_source(ref BLOB PRIMARY KEY,stream TEXT,pos INTEGER,instance TEXT) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS source_instance ON trace_source(instance,ref);
CREATE TABLE IF NOT EXISTS trace_gap(stream TEXT,pos INTEGER,instance TEXT,PRIMARY KEY(stream,pos)) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS gap_scope ON trace_gap(instance);
CREATE INDEX IF NOT EXISTS source_chunk ON trace_source(stream,pos);
CREATE TABLE IF NOT EXISTS trace_bind(ref BLOB,leg INTEGER,raw BLOB,stream TEXT,pos INTEGER,instance TEXT,
    PRIMARY KEY(ref,leg)) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS bind_chunk ON trace_bind(stream,pos);
CREATE INDEX IF NOT EXISTS bind_leg ON trace_bind(instance,leg,ref);
CREATE TABLE IF NOT EXISTS trace_leg(instance TEXT,leg INTEGER,stream TEXT,pos INTEGER,
    PRIMARY KEY(instance,leg,stream,pos)) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS leg_chunk ON trace_leg(stream,pos);
CREATE TABLE IF NOT EXISTS trace_owner(instance TEXT,leg INTEGER,account INTEGER,run TEXT,evicted INTEGER DEFAULT 0,
    PRIMARY KEY(instance,leg)) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS owner_run ON trace_owner(account,run);
CREATE TRIGGER IF NOT EXISTS trace_cleanup AFTER DELETE ON chunk BEGIN
    DELETE FROM trace_bind WHERE ref IN (SELECT ref FROM trace_source WHERE stream=OLD.stream AND pos=OLD.pos);
    DELETE FROM trace_source WHERE stream=OLD.stream AND pos=OLD.pos;
    DELETE FROM trace_bind WHERE stream=OLD.stream AND pos=OLD.pos
        AND NOT EXISTS(SELECT 1 FROM trace_source s WHERE s.ref=trace_bind.ref);
    DELETE FROM trace_gap WHERE stream=OLD.stream AND pos=OLD.pos;
    DELETE FROM trace_leg WHERE stream=OLD.stream AND pos=OLD.pos;
END;
CREATE TRIGGER IF NOT EXISTS trace_leg_cleanup AFTER DELETE ON trace_leg BEGIN
    UPDATE trace_owner SET evicted=1 WHERE instance=OLD.instance AND leg=OLD.leg AND evicted=0;
    DELETE FROM trace_owner WHERE instance=OLD.instance AND leg=OLD.leg
        AND NOT EXISTS(SELECT 1 FROM trace_leg WHERE instance=OLD.instance AND leg=OLD.leg)
        AND NOT EXISTS(SELECT 1 FROM trace_bind WHERE instance=OLD.instance AND leg=OLD.leg);
END;
CREATE TRIGGER IF NOT EXISTS trace_bind_cleanup AFTER DELETE ON trace_bind BEGIN
    UPDATE trace_owner SET evicted=1 WHERE instance=OLD.instance AND leg=OLD.leg AND evicted=0;
    DELETE FROM trace_owner WHERE instance=OLD.instance AND leg=OLD.leg
        AND NOT EXISTS(SELECT 1 FROM trace_leg WHERE instance=OLD.instance AND leg=OLD.leg)
        AND NOT EXISTS(SELECT 1 FROM trace_bind WHERE instance=OLD.instance AND leg=OLD.leg);
END;";

// 老流没有实例标识，只允许按原始块导出，不能凭 PID 推断执行归属。
pub(super) fn instance(stream: &str) -> Option<&str> {
    let (_, rest) = stream.split_once('-')?;
    let (id, ring) = rest.split_once('-')?;
    uuid::Uuid::parse_str(ring).ok()?;
    (id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit())).then_some(id)
}

fn owner(mut events: &[u8]) -> Option<(i64, &str)> {
    events = events.strip_prefix(&[111])?;
    let account = axile_trace::scalar(&mut events, 111).ok()?.parse().ok()?;
    let run = axile_trace::scalar(&mut events, 111).ok()?;
    (events.is_empty() && !run.is_empty()).then_some((account, run))
}

pub(super) fn add(db: &Connection, stream: &str, pos: u64, data: &[u8]) -> Result<()> {
    let mut legs = HashSet::new();
    let scope = instance(stream);
    let rows = axile_trace::envelopes(data);
    let mut gap = rows.is_err();
    for (raw, row) in rows.into_iter().flatten() {
        match row {
            Ok(Envelope::Pending(id)) => {
                db.execute(
                    "INSERT OR IGNORE INTO trace_source VALUES(?,?,?,?)",
                    params![id.to_be_bytes(), stream, pos, scope],
                )?;
            }
            Ok(Envelope::Bind(id, leg)) => {
                db.execute(
                    "INSERT OR IGNORE INTO trace_bind VALUES(?,?,?,?,?,?)",
                    params![id.to_be_bytes(), leg as i64, raw, stream, pos, scope],
                )?;
            }
            Ok(Envelope::Leg(leg, events)) => {
                if let Some(instance) = scope {
                    legs.insert(leg);
                    if let Some((account, run)) = owner(events) {
                        db.execute(
                            "INSERT INTO trace_owner(instance,leg,account,run) VALUES(?,?,?,?)
                        ON CONFLICT(instance,leg) DO UPDATE SET run=NULL
                        WHERE account!=excluded.account OR run!=excluded.run",
                            params![instance, leg as i64, account, run],
                        )?;
                    }
                }
            }
            Ok(Envelope::Gap) | Err(_) => gap = true,
            Ok(Envelope::Other | Envelope::Table) => {}
        }
    }
    if gap {
        db.execute(
            "INSERT OR IGNORE INTO trace_gap VALUES(?,?,?)",
            params![stream, pos, scope],
        )?;
    }
    for leg in legs {
        db.execute(
            "INSERT OR IGNORE INTO trace_leg VALUES(?,?,?,?)",
            params![scope, leg as i64, stream, pos],
        )?;
    }
    Ok(())
}

pub(super) fn ready(db: &Connection) -> rusqlite::Result<bool> {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='trace_source')",
        [],
        |r| r.get(0),
    )
}

pub(super) fn init(db: &mut Connection) -> Result<()> {
    if ready(db)? {
        return Ok(());
    }
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if ready(&tx)? {
        return Ok(());
    }
    tx.execute_batch(INDEX)?;
    {
        let mut statement = tx.prepare("SELECT stream,pos,data FROM chunk")?;
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            add(
                &tx,
                row.get_ref(0)?.as_str()?,
                row.get(1)?,
                &axile_trace::unpack(row.get_ref(2)?.as_blob()?)?,
            )?;
        }
    }
    tx.commit()?;
    Ok(())
}
