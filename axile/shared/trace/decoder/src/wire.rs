//! Cheap structural inspection. No map, allocation of field values or business interpretation.
use std::{collections::HashMap, io};
// AXTRACE4 structural metadata, separate from all module-local typed sites.
pub const MAX_ROW: usize = 4096;
pub const OWNER: u8 = 111;
pub const CONTEXT_OWNER: u8 = 117;
pub const COMPLETE: u8 = 118;
pub const INCOMPLETE: u8 = 119;
pub const LEG: u8 = 0x10;
pub const UNKNOWN: u8 = 0x20;
pub const BIND: u8 = 0x40;
pub const PENDING: u8 = 0x60;
pub const TRUNCATED: u32 = 1;
pub const UNWIND: u32 = 2;
pub const PANIC: u32 = 3;
pub const FIELD: u32 = 4;
pub const TYPED: u64 = 1;

// Only a table explicitly declaring nanosecond ticks uses these markers.
// The marker itself references a common layout. Zero means a normal varint
// dictionary index follows the tick (including inline layout fallback).
pub const PRECISE: u128 = 1 << u64::BITS;
pub const FACT: u32 = FIELD + 1;
pub const LAST_FACT: u32 = OWNER as u32 - 1;
pub const fn fact_tag(index: u32) -> u8 {
    if index <= LAST_FACT - FACT {
        (FACT + index) as u8
    } else {
        FACT as u8
    }
}

pub(crate) fn invalid() -> io::Error {
    io::ErrorKind::InvalidData.into()
}
pub(crate) fn number(data: &mut &[u8]) -> io::Result<u64> {
    let mut n = 0;
    for shift in (0..64).step_by(7) {
        let (&b, tail) = data.split_first().ok_or_else(invalid)?;
        *data = tail;
        if b == 0 || (shift == 63 && b > 1) {
            return Err(invalid());
        }
        n |= ((b & 127) as u64) << shift;
        if b < 128 {
            return Ok(n);
        }
    }
    Err(invalid())
}
pub(crate) fn reference(data: &mut &[u8]) -> io::Result<u128> {
    let mut id = 0;
    for shift in (0..128).step_by(7) {
        let (&b, tail) = data.split_first().ok_or_else(invalid)?;
        *data = tail;
        if b == 0 || (shift == 126 && b > 3) {
            return Err(invalid());
        }
        id |= ((b & 127) as u128) << shift;
        if b < 128 {
            return Ok(id);
        }
    }
    Err(invalid())
}

fn binding(mut body: &[u8]) -> io::Result<(u128, u64)> {
    let id = reference(&mut body)?;
    let leg = number(&mut body)?;
    if !body.is_empty() || leg == 0 || id == 0 {
        return Err(invalid());
    }
    Ok((id, leg))
}

fn records(data: &[u8]) -> io::Result<&[u8]> {
    let rows = data.strip_prefix(crate::MAGIC4).ok_or_else(invalid)?;
    if !rows.is_empty() && !rows.ends_with(&[0]) {
        return Err(invalid());
    }
    Ok(rows)
}

/// Inspect routing information without loading source maps or decoding event payloads.
#[derive(Debug)]
pub enum Envelope<'a> {
    Table,
    Gap,
    Pending(u128),
    Bind(u128, u64),
    Leg(u64, &'a [u8]),
    Context(u64, &'a [u8]),
    Standalone(&'a [u8]),
    Unknown(&'a [u8]),
}

pub(crate) fn pending(body: &[u8], footer: u8) -> io::Result<(&[u8], u128)> {
    let size = usize::from(footer & 0x1f);
    let (events, mut tail) = body.split_at(body.len().checked_sub(size).ok_or_else(invalid)?);
    let id = reference(&mut tail)?;
    if !tail.is_empty() || id == 0 {
        return Err(invalid());
    }
    Ok((events, id))
}

fn envelope(row: &[u8]) -> io::Result<Envelope<'_>> {
    let Some((&footer, body)) = row.split_last() else {
        return Ok(Envelope::Gap);
    };
    match footer {
        crate::schema::TABLE => Ok(Envelope::Table),
        // The row passed here excludes its terminating zero. Dictionary
        // segments are bounded separately by MAX_LAYOUTS.
        _ if row.len() >= MAX_ROW => Err(invalid()),
        BIND => {
            let (id, leg) = binding(body)?;
            Ok(Envelope::Bind(id, leg))
        }
        f if f & 0xe0 == PENDING => Ok(Envelope::Pending(pending(body, f)?.1)),
        1..=10 | 0x11..=0x1a => {
            let size = usize::from(footer & !LEG);
            let (events, mut tail) =
                body.split_at(body.len().checked_sub(size).ok_or_else(invalid)?);
            let leg = number(&mut tail)?;
            if !tail.is_empty() {
                return Err(invalid());
            }
            if leg == 0 {
                return Err(invalid());
            }
            if footer & LEG == 0 {
                Ok(Envelope::Context(leg, events))
            } else {
                Ok(Envelope::Leg(leg, events))
            }
        }
        crate::schema::STANDALONE => Ok(Envelope::Standalone(body)),
        UNKNOWN => Ok(Envelope::Unknown(body)),
        _ => Err(invalid()),
    }
}

pub fn envelopes(
    data: &[u8],
) -> io::Result<impl Iterator<Item = (&[u8], io::Result<Envelope<'_>>)>> {
    let rows = records(data)?;
    Ok(rows
        .split_inclusive(|b| *b == 0)
        .map(|raw| (raw, envelope(&raw[..raw.len() - 1]))))
}

/// Read one scalar from a designated metadata site.
pub fn scalar<'a>(input: &mut &'a [u8], site: u32) -> io::Result<&'a str> {
    if number(input)? != u64::from(FIELD) || number(input)? != u64::from(site) {
        return Err(invalid());
    }
    let size = usize::try_from(number(input)? - 1).map_err(|_| invalid())?;
    let (text, rest) = input.split_at_checked(size).ok_or_else(invalid)?;
    *input = rest;
    std::str::from_utf8(text).map_err(|_| invalid())
}

/// First pass over all available streams. Conflicting assignments stay unresolved.
#[derive(Default)]
pub struct Bindings(HashMap<u128, Option<u64>>);

impl Bindings {
    pub fn scan(&mut self, data: &[u8]) -> io::Result<()> {
        let bytes = crate::unpack(data)?;
        for (_, row) in envelopes(&bytes)? {
            if let Envelope::Bind(id, leg) = row? {
                let seen = self.0.entry(id).or_insert(Some(leg));
                if *seen != Some(leg) {
                    *seen = None;
                }
            }
        }
        Ok(())
    }

    pub(crate) fn get(&self, id: u128) -> Result<u64, &'static str> {
        match self.0.get(&id) {
            Some(Some(leg)) => Ok(*leg),
            Some(None) => Err("绑定冲突"),
            None => Err("等待绑定"),
        }
    }
}
