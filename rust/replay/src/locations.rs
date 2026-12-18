//! Compact raw locations, not facts: immutable pages are published with their source commit.
use crate::common::{failure, io_error, ReplayResult, JS_SAFE};
use rusqlite::{params, Connection};
use sha2::{Digest, Sha256};

pub const PAGE_ROWS: usize = 256;
pub const BLOCK_ROWS: usize = 1024;
pub const COMMIT_ROWS: usize = 32_768;
const CHECKSUM_BYTES: usize = 16;
// Maximum varint widths: time delta (8), zigzag block delta (5), line (2).
pub const PAGE_BYTES: usize = PAGE_ROWS * (8 + 5 + 2) + CHECKSUM_BYTES;

pub struct Location {
    pub seq: u64,
    pub time: u64,
    pub block: u64,
    pub line: usize,
}

fn varint(output: &mut Vec<u8>, mut value: u64) {
    while value >= 128 {
        output.push((value as u8 & 127) | 128);
        value >>= 7;
    }
    output.push(value as u8);
}

fn seal(bytes: &mut Vec<u8>) {
    let hash = Sha256::digest(&bytes);
    bytes.extend_from_slice(&hash[..CHECKSUM_BYTES]);
}

pub fn block_positions(rows: &[(u64, u64)]) -> ReplayResult<Vec<u8>> {
    if rows.is_empty() || rows.len() > BLOCK_ROWS {
        return Err(failure("BUDGET", "raw block location count"));
    }
    let mut output = Vec::new();
    varint(&mut output, rows.len() as u64);
    varint(&mut output, rows[0].1);
    let (mut sequence, mut time) = rows[0];
    for (i, &(seq, observed)) in rows.iter().enumerate() {
        if seq == 0
            || seq > JS_SAFE
            || observed > JS_SAFE
            || observed < time
            || i > 0 && seq <= sequence
        {
            return Err(failure("CORRUPT", "raw block locations"));
        }
        varint(&mut output, seq - sequence);
        varint(&mut output, observed - time);
        sequence = seq;
        time = observed;
    }
    seal(&mut output);
    Ok(output)
}

pub fn publish(
    db: &Connection,
    recording: &str,
    rows: &mut [Location],
    market: &mut Vec<crate::market::Pending>,
    through: u64,
    watermark: u64,
) -> ReplayResult<()> {
    crate::market::publish(db, recording, market)?;
    if rows.len() > COMMIT_ROWS {
        return Err(failure("BUDGET", "raw commit location count"));
    }
    rows.sort_unstable_by_key(|row| row.seq);
    let (mut sequence, mut time): (u64, u64) = db
        .query_row(
            "SELECT seq,watermark FROM recordings WHERE id=?1",
            [recording],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(io_error)?;
    crate::index::finish_links(db, recording, sequence)?;
    if watermark < time || watermark > JS_SAFE || through > JS_SAFE {
        return Err(failure("CORRUPT", "raw location watermark"));
    }
    for row in rows.iter() {
        if row.seq != sequence + 1
            || row.time < time
            || row.time > watermark
            || row.block == 0
            || row.block > u32::MAX as u64
            || row.line >= BLOCK_ROWS
        {
            return Err(failure("CORRUPT", "raw location prefix"));
        }
        sequence = row.seq;
        time = row.time;
    }
    if sequence != through {
        return Err(failure("CORRUPT", "raw location prefix length"));
    }
    // A rowid table keeps these blobs in leaf pages instead of mostly empty overflow pages.
    for page in rows.chunks(PAGE_ROWS) {
        let mut bytes = Vec::new();
        let (mut time, mut block) = (page[0].time, 0i64);
        for row in page {
            varint(&mut bytes, row.time - time);
            let delta = row.block as i64 - block;
            varint(&mut bytes, ((delta << 1) ^ (delta >> 63)) as u64);
            varint(&mut bytes, row.line as u64);
            time = row.time;
            block = row.block as i64;
        }
        seal(&mut bytes);
        db.execute(
            "INSERT INTO location_pages VALUES (?1,?2,?3,?4,?5,?6)",
            params![
                recording,
                page[0].seq,
                page.last().unwrap().seq,
                page[0].time,
                time,
                bytes
            ],
        )
        .map_err(io_error)?;
    }
    Ok(())
}
