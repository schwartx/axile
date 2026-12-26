//! 同一压缩块可包含多个操作。只索引归属、范围、绑定和缺口。
use axile_trace::decoder::wire::{COMPLETE, CONTEXT_OWNER, INCOMPLETE, OWNER};
use std::collections::HashSet;

use anyhow::Result;
use axile_trace::Envelope;
use rusqlite::{params, Connection, TransactionBehavior};

// Contexts start open. A definitive loss always wins over a late close.
pub(super) const CLOSED: i64 = 1;
const LOST: i64 = 2;

const INDEX: &str = "
CREATE TABLE IF NOT EXISTS trace_chunk(seq INTEGER PRIMARY KEY AUTOINCREMENT, stream TEXT NOT NULL,
    pos INTEGER NOT NULL, collected INTEGER NOT NULL, size INTEGER NOT NULL, UNIQUE(stream,pos));
CREATE INDEX IF NOT EXISTS trace_age ON trace_chunk(collected);
CREATE TABLE IF NOT EXISTS trace_capacity(id INTEGER PRIMARY KEY, bytes INTEGER NOT NULL);
INSERT OR IGNORE INTO trace_capacity VALUES(1,(SELECT COALESCE(SUM(size),0) FROM trace_chunk));
CREATE TRIGGER IF NOT EXISTS trace_capacity_add AFTER INSERT ON trace_chunk BEGIN
    UPDATE trace_capacity SET bytes=bytes+NEW.size WHERE id=1;
END;
CREATE TRIGGER IF NOT EXISTS trace_capacity_remove AFTER DELETE ON trace_chunk BEGIN
    UPDATE trace_capacity SET bytes=bytes-OLD.size WHERE id=1;
END;
CREATE TABLE IF NOT EXISTS trace_context(instance TEXT,ctx INTEGER,account INTEGER,run TEXT,kind TEXT,
    state INTEGER DEFAULT 0,evicted INTEGER DEFAULT 0,PRIMARY KEY(instance,ctx)) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS context_run ON trace_context(account,run);
CREATE TABLE IF NOT EXISTS trace_part(instance TEXT,ctx INTEGER,stream TEXT,pos INTEGER,
    PRIMARY KEY(instance,ctx,stream,pos)) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS part_chunk ON trace_part(stream,pos);
CREATE TABLE IF NOT EXISTS trace_expired(account INTEGER,run TEXT,expired INTEGER,PRIMARY KEY(account,run)) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS trace_expiry ON trace_expired(expired);
CREATE TRIGGER IF NOT EXISTS trace_part_cleanup AFTER DELETE ON trace_part BEGIN
    UPDATE trace_context SET evicted=1 WHERE instance=OLD.instance AND ctx=OLD.ctx;
    DELETE FROM trace_context WHERE instance=OLD.instance AND ctx=OLD.ctx
        AND NOT EXISTS(SELECT 1 FROM trace_part WHERE instance=OLD.instance AND ctx=OLD.ctx);
END;
CREATE TRIGGER IF NOT EXISTS trace_expire_context AFTER DELETE ON trace_context WHEN OLD.run IS NOT NULL BEGIN
    INSERT OR REPLACE INTO trace_expired VALUES(OLD.account, OLD.run, unixepoch());
END;
CREATE TRIGGER IF NOT EXISTS trace_v4_cleanup AFTER DELETE ON chunk BEGIN
    DELETE FROM trace_chunk WHERE stream=OLD.stream AND pos=OLD.pos;
    DELETE FROM trace_part WHERE stream=OLD.stream AND pos=OLD.pos;
END;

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
CREATE TRIGGER IF NOT EXISTS trace_expire_leg AFTER DELETE ON trace_owner WHEN OLD.run IS NOT NULL BEGIN
    INSERT OR REPLACE INTO trace_expired VALUES(OLD.account, OLD.run, unixepoch());
END;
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

// 旧 Ring 可能含任意异常文本。名称不匹配时不读、不删、不纳入选择。
pub(in crate::supervisor::server) fn instance(stream: &str) -> Option<&str> {
    let (pid, rest) = stream.split_once('-')?;
    pid.parse::<u32>().ok()?;
    let (id, ring) = rest.split_once("-v4-")?;
    uuid::Uuid::parse_str(ring).ok()?;
    (id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit())).then_some(id)
}

fn owner(mut events: &[u8]) -> Option<(i64, &str)> {
    events = events.strip_prefix(&[OWNER])?;
    let account = axile_trace::scalar(&mut events, OWNER.into())
        .ok()?
        .parse()
        .ok()?;
    let run = axile_trace::scalar(&mut events, OWNER.into()).ok()?;
    (events.is_empty() && !run.is_empty()).then_some((account, run))
}

fn operation(mut data: &[u8]) -> Option<(i64, &str, &str)> {
    let account = axile_trace::scalar(&mut data, CONTEXT_OWNER.into())
        .ok()?
        .parse()
        .ok()?;
    let run = axile_trace::scalar(&mut data, CONTEXT_OWNER.into()).ok()?;
    let kind = axile_trace::scalar(&mut data, CONTEXT_OWNER.into()).ok()?;
    (data.is_empty() && !run.is_empty() && !kind.is_empty()).then_some((account, run, kind))
}

pub(super) fn add(db: &Connection, stream: &str, pos: u64, data: &mut Vec<u8>) -> Result<()> {
    let mut legs = HashSet::new();
    let scope = instance(stream).ok_or_else(|| anyhow::anyhow!("unknown stream"))?;
    let mut contexts = HashSet::new();
    let rows = axile_trace::envelopes(data);
    let mut gap = rows.is_err();
    // The owner and completion are durable in this same transaction. Only
    // skip exact, routing-only rows. Keep bindings and all observation bytes.
    let mut payload = Vec::new();
    let mut offset = axile_trace::MAGIC4.len();
    for (raw, row) in rows.into_iter().flatten() {
        let mut routing_only = false;
        match row {
            Ok(Envelope::Pending(id)) => {
                db.execute(
                    "INSERT INTO trace_source VALUES(?,?,?,?) ON CONFLICT(ref) DO UPDATE SET instance=NULL",
                    params![id.to_be_bytes(), stream, pos, scope],
                )?;
            }
            Ok(Envelope::Bind(id, leg)) => {
                db.execute(
                    "INSERT INTO trace_bind VALUES(?,?,?,?,?,?) ON CONFLICT(ref,leg) DO UPDATE SET instance=NULL WHERE instance!=excluded.instance",
                    params![id.to_be_bytes(), leg as i64, raw, stream, pos, scope],
                )?;
            }
            Ok(Envelope::Leg(leg, events)) => {
                legs.insert(leg);
                if let Some((account, run)) = owner(events) {
                    db.execute(
                        "INSERT INTO trace_owner(instance,leg,account,run) VALUES(?,?,?,?)
                        ON CONFLICT(instance,leg) DO UPDATE SET run=NULL
                        WHERE account!=excluded.account OR run!=excluded.run",
                        params![scope, leg as i64, account, run],
                    )?;
                    routing_only = true;
                } else if events.starts_with(&[OWNER]) {
                    gap = true;
                }
            }
            Ok(Envelope::Context(ctx, events)) => {
                contexts.insert(ctx);
                let key = ctx as i64;
                if let Some(data) = events.strip_prefix(&[CONTEXT_OWNER]) {
                    if let Some((account, run, kind)) = operation(data) {
                        db.execute("INSERT INTO trace_context(instance,ctx,account,run,kind) VALUES(?,?,?,?,?)
                          ON CONFLICT(instance,ctx) DO UPDATE SET
                          run=CASE WHEN account IS NULL OR (account=excluded.account AND run=excluded.run AND kind=excluded.kind)
                                THEN excluded.run ELSE NULL END, account=excluded.account,kind=excluded.kind",
                          params![scope,key,account,run,kind])?;
                        routing_only = true;
                    } else {
                        gap = true;
                    }
                } else if matches!(events, [COMPLETE] | [INCOMPLETE]) {
                    db.execute(
                        "INSERT INTO trace_context(instance,ctx,state) VALUES(?,?,?)
                        ON CONFLICT(instance,ctx) DO UPDATE SET state=MAX(state,excluded.state)",
                        params![
                            scope,
                            key,
                            if events[0] == COMPLETE { CLOSED } else { LOST }
                        ],
                    )?;
                    routing_only = true;
                }
            }
            Ok(Envelope::Gap) | Err(_) => gap = true,
            Ok(Envelope::Unknown(_) | Envelope::Standalone(_) | Envelope::Table) => {}
        }
        if routing_only {
            if payload.is_empty() {
                payload.reserve(data.len());
                payload.extend_from_slice(&data[..offset]);
            }
        } else if !payload.is_empty() {
            payload.extend_from_slice(raw);
        }
        offset += raw.len();
    }
    if gap {
        db.execute(
            "INSERT OR IGNORE INTO trace_gap VALUES(?,?,?)",
            params![stream, pos, scope],
        )?;
    } else {
        if !payload.is_empty() {
            *data = payload;
        }
        axile_trace::decoder::trim_dictionary(data);
    }
    for ctx in contexts {
        db.execute(
            "INSERT OR IGNORE INTO trace_part VALUES(?,?,?,?)",
            params![scope, ctx as i64, stream, pos],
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
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='trace_capacity')",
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
    // No backfill from unverified legacy archives.
    tx.commit()?;
    Ok(())
}

/// Only new AXTRACE4 chunks participate. Retain bounded tombstones for a useful
/// distinction between expired material and an operation that has not arrived.
pub(super) fn prune(db: &mut Connection) -> Result<()> {
    let days = number("AXILE_TRACE_DAYS", 14, 3650);
    let cap = number("AXILE_TRACE_MIB", 512, 1_048_576) << 20;
    // Check the maintained byte count and oldest timestamps before taking a
    // write lock. Empty collector ticks must not scan the retained archive.
    let needed: bool = db.query_row(
        "SELECT (SELECT bytes FROM trace_capacity WHERE id=1)>?1
        OR EXISTS(SELECT 1 FROM trace_chunk WHERE collected<unixepoch()-?2)
        OR EXISTS(SELECT 1 FROM trace_expired WHERE expired<unixepoch()-2592000)",
        params![cap, days * 86400],
        |r| r.get(0),
    )?;
    if !needed {
        return Ok(());
    }
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut size: i64 = tx.query_row("SELECT bytes FROM trace_capacity WHERE id=1", [], |r| {
        r.get(0)
    })?;
    let victims = {
        let mut q = tx.prepare(
            "SELECT stream,pos,size,collected<unixepoch()-? FROM trace_chunk ORDER BY collected,seq",
        )?;
        let mut rows = q.query([days * 86400])?;
        let mut victims = Vec::new();
        while let Some(r) = rows.next()? {
            if size <= cap && !r.get::<_, bool>(3)? {
                break;
            }
            size -= r.get::<_, i64>(2)?;
            victims.push((r.get::<_, String>(0)?, r.get::<_, i64>(1)?));
        }
        victims
    };
    for (stream, pos) in victims {
        tx.execute(
            "DELETE FROM chunk WHERE stream=? AND pos=?",
            params![stream, pos],
        )?;
    }
    tx.execute(
        "DELETE FROM trace_expired WHERE expired < unixepoch()-2592000",
        [],
    )?;
    tx.execute(
        "DELETE FROM trace_expired WHERE (account,run) IN
        (SELECT account,run FROM trace_expired ORDER BY expired DESC LIMIT -1 OFFSET 8192)",
        [],
    )?;
    tx.commit()?;
    Ok(())
}

fn number(name: &str, default: i64, max: i64) -> i64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|v| (1..=max).contains(v))
        .unwrap_or(default)
}
