use std::{
    collections::HashMap,
    fmt,
    io::{self, Write},
};
pub const MAGIC: &[u8; 8] = b"AXTRACE3";
pub(crate) const LEGACY: &[u8; 8] = b"AXTRACE2";
pub(crate) const LEG: u8 = 0x10;
pub(crate) const UNKNOWN: u8 = 0x20;
pub(crate) const BIND: u8 = 0x40;
pub(crate) const PENDING: u8 = 0x60;
pub(crate) const TRUNCATED: u32 = 1;
pub(crate) const UNWIND: u32 = 2;
pub(crate) const PANIC: u32 = 3;
pub(crate) const FIELD: u32 = 4;

pub(crate) struct Field {
    data: [u8; 255],
    len: usize,
}
impl Default for Field {
    fn default() -> Self {
        Self {
            data: [0; 255],
            len: 0,
        }
    }
}
impl Field {
    pub fn bytes(&self) -> &[u8] {
        &self.data[..self.len]
    }
}
impl fmt::Write for Field {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        if s.len() > self.data.len() - self.len {
            return Err(fmt::Error);
        }
        self.data[self.len..self.len + s.len()].copy_from_slice(s.as_bytes());
        self.len += s.len();
        Ok(())
    }
}
pub(crate) fn invalid() -> io::Error {
    io::ErrorKind::InvalidData.into()
}
fn number(data: &mut &[u8]) -> io::Result<u64> {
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
    if !body.is_empty() {
        return Err(invalid());
    }
    Ok((id, leg))
}

fn records(data: &[u8]) -> io::Result<(bool, &[u8])> {
    let legacy = data.starts_with(LEGACY);
    let rows = data
        .strip_prefix(if legacy {
            LEGACY
        } else if data.starts_with(crate::MAGIC4) {
            crate::MAGIC4
        } else {
            MAGIC
        })
        .ok_or_else(invalid)?;
    if !rows.is_empty() && !rows.ends_with(&[0]) {
        return Err(invalid());
    }
    Ok((legacy, rows))
}

/// Inspect routing information without loading source maps or decoding event payloads.
pub enum Envelope<'a> {
    Table,
    Gap,
    Pending(u128),
    Bind(u128, u64),
    Leg(u64, &'a [u8]),
    Other,
}

fn pending(body: &[u8], footer: u8) -> io::Result<(&[u8], u128)> {
    let size = usize::from(footer & 0x1f);
    let (events, mut tail) = body.split_at(body.len().checked_sub(size).ok_or_else(invalid)?);
    let id = reference(&mut tail)?;
    if !tail.is_empty() {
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
        BIND => {
            let (id, leg) = binding(body)?;
            Ok(Envelope::Bind(id, leg))
        }
        f if f & 0xe0 == PENDING => Ok(Envelope::Pending(pending(body, f)?.1)),
        0x11..=0x1a => {
            let size = usize::from(footer & !LEG);
            let (events, mut tail) =
                body.split_at(body.len().checked_sub(size).ok_or_else(invalid)?);
            let leg = number(&mut tail)?;
            if !tail.is_empty() {
                return Err(invalid());
            }
            Ok(Envelope::Leg(leg, events))
        }
        _ => Ok(Envelope::Other),
    }
}

pub fn envelopes(
    data: &[u8],
) -> io::Result<impl Iterator<Item = (&[u8], io::Result<Envelope<'_>>)>> {
    let (legacy, rows) = records(data)?;
    let rows = if legacy { &[][..] } else { rows };
    Ok(rows
        .split_inclusive(|b| *b == 0)
        .map(|raw| (raw, envelope(&raw[..raw.len() - 1]))))
}

/// Read one scalar from a designated metadata site.
pub fn scalar<'a>(input: &mut &'a [u8], site: u32) -> io::Result<&'a str> {
    if number(input)? != FIELD.into() || number(input)? != site.into() {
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
        let data = crate::unpack(data)?;
        let (legacy, rows) = records(&data)?;
        if !legacy {
            for row in rows.split(|b| *b == 0) {
                if let Some(body) = row.strip_suffix(&[BIND]) {
                    let (id, leg) = binding(body)?;
                    let seen = self.0.entry(id).or_insert(Some(leg));
                    if *seen != Some(leg) {
                        *seen = None;
                    }
                }
            }
        }
        Ok(())
    }

    pub fn decode(&self, data: &[u8], map: &str, mut out: impl Write) -> io::Result<()> {
        visit_with(self, data, map, |site, text| match text {
            Some(v) => writeln!(out, "{site}\t{v:?}"),
            None => writeln!(out, "{site}"),
        })
    }
}

/// Decode complete trace-reader output using the original build's TSV map.
pub fn decode(data: &[u8], map: &str, out: impl Write) -> io::Result<()> {
    let mut bindings = Bindings::default();
    bindings.scan(data)?;
    bindings.decode(data, map, out)
}

pub fn visit(
    data: &[u8],
    map: &str,
    emit: impl FnMut(&str, Option<&str>) -> io::Result<()>,
) -> io::Result<()> {
    let mut bindings = Bindings::default();
    bindings.scan(data)?;
    visit_with(&bindings, data, map, emit)
}

fn visit_with(
    bindings: &Bindings,
    data: &[u8],
    map: &str,
    mut emit: impl FnMut(&str, Option<&str>) -> io::Result<()>,
) -> io::Result<()> {
    let raw = crate::unpack(data)?;
    let data = raw.as_ref();
    let mut table = crate::schema::Table::default();
    let mut labels = HashMap::new();
    let mut sites = HashMap::new();
    for line in map.lines() {
        let (key, label) = line.split_once('\t').ok_or_else(invalid)?;
        if let Some((build, id)) = key.split_once('/') {
            let build = u128::from_str_radix(build, 16).map_err(|_| invalid())?;
            let id = id.parse::<u32>().map_err(|_| invalid())?;
            if labels.insert((build, id), label).is_some() {
                return Err(invalid());
            }
            continue;
        }
        let id = key.parse::<u32>().map_err(|_| invalid())?;
        if sites.insert(id, label).is_some() {
            return Err(invalid());
        }
    }
    let data_is_v4 = data.starts_with(crate::MAGIC4);
    let (legacy, data) = records(data)?;
    for record in data.split_inclusive(|b| *b == 0) {
        let mut row = &record[..record.len() - 1];
        if row.is_empty() {
            emit("GAP", None)?;
            continue;
        }
        if legacy {
            emit(&format!("context={}", number(&mut row)?), None)?;
        } else {
            let (&footer, body) = row.split_last().ok_or_else(invalid)?;
            if data_is_v4 && footer == crate::schema::STANDALONE {
                let mut data = body;
                let rendered = table.render(&mut data, &labels)?;
                if !data.is_empty() {
                    return Err(invalid());
                }
                emit(&rendered, None)?;
                emit("END", None)?;
                continue;
            }
            if footer == crate::schema::TABLE {
                table.load(body)?;
                continue;
            }
            if footer == BIND {
                let (id, leg) = binding(body)?;
                emit(&format!("Bind record={id:032x} leg={leg}"), None)?;
                emit("END", None)?;
                continue;
            } else if footer & 0xe0 == PENDING {
                let (events, id) = pending(body, footer)?;
                row = events;
                let source = match bindings.0.get(&id) {
                    Some(Some(leg)) => {
                        emit(&format!("context=leg:{leg}"), None)?;
                        "Bind"
                    }
                    other => {
                        emit("context=unknown", None)?;
                        if other.is_some() {
                            "conflict"
                        } else {
                            "pending"
                        }
                    }
                };
                emit(&format!("record={id:032x} source={source}"), None)?;
            } else if footer == UNKNOWN {
                row = body;
                emit("context=unknown", None)?;
            } else {
                let size = usize::from(footer & !LEG);
                if !(1..=10).contains(&size) || size > body.len() {
                    return Err(invalid());
                }
                let (events, mut tail) = body.split_at(body.len() - size);
                let id = number(&mut tail)?;
                if !tail.is_empty() {
                    return Err(invalid());
                }
                let prefix = if footer & LEG != 0 { "leg:" } else { "" };
                emit(&format!("context={prefix}{id}"), None)?;
                row = events;
            }
        }
        let mut status = "END";
        while !row.is_empty() {
            let token = u32::try_from(number(&mut row)?).map_err(|_| invalid())?;
            match token {
                TRUNCATED => emit("TRUNCATED", None)?,
                PANIC => status = "PANIC",
                _ => {
                    let id = if token == UNWIND || token == FIELD {
                        number(&mut row)?
                    } else {
                        u64::from(token)
                    };
                    if token == FIELD && id == 1 {
                        emit(&table.render(&mut row, &labels)?, None)?;
                        continue;
                    }
                    let id = u32::try_from(id).map_err(|_| invalid())?;
                    let fallback;
                    let site = if let Some(label) = sites.get(&id) {
                        *label
                    } else if data_is_v4 {
                        fallback = format!("site={id}");
                        &fallback
                    } else {
                        return Err(invalid());
                    };
                    if token == FIELD {
                        let len = usize::try_from(number(&mut row)? - 1).map_err(|_| invalid())?;
                        let (text, rest) = row.split_at_checked(len).ok_or_else(invalid)?;
                        let bytes: Vec<_> =
                            text.iter().map(|&x| if x == 255 { 0 } else { x }).collect();
                        emit(
                            site,
                            Some(std::str::from_utf8(&bytes).map_err(|_| invalid())?),
                        )?;
                        row = rest;
                    } else if token == UNWIND {
                        emit(&format!("UNWIND\t{site}"), None)?
                    } else {
                        emit(site, None)?
                    }
                }
            }
        }
        emit(status, None)?;
    }
    Ok(())
}

// Keep arbitrary user Display implementations off the writer thread.
pub trait Scalar: std::fmt::Display {}
macro_rules! scalars {($($t:ty),*)=>{$(impl Scalar for $t {})*}}
scalars!(
    u8, u16, u32, u64, u128, usize, i8, i16, i32, i64, i128, isize, bool, f32, f64, str, String
);
impl<T: Scalar + ?Sized> Scalar for &T {}
