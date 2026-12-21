use std::{
    collections::HashMap,
    fmt,
    io::{self, Write},
};
pub const MAGIC: &[u8; 8] = b"AXTRACE2";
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
fn invalid() -> io::Error {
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
/// Decode complete trace-reader output using the original build's TSV map.
pub fn decode(data: &[u8], map: &str, mut out: impl Write) -> io::Result<()> {
    visit(data, map, |site, text| match text {
        Some(v) => writeln!(out, "{site}\t{v:?}"),
        None => writeln!(out, "{site}"),
    })
}

pub fn visit(
    data: &[u8],
    map: &str,
    mut emit: impl FnMut(&str, Option<&str>) -> io::Result<()>,
) -> io::Result<()> {
    let mut sites = HashMap::new();
    for line in map.lines() {
        let (key, label) = line.split_once('\t').ok_or_else(invalid)?;
        let id = key.parse::<u32>().map_err(|_| invalid())?;
        if sites.insert(id, label).is_some() {
            return Err(invalid());
        }
    }
    let data = data.strip_prefix(MAGIC).ok_or_else(invalid)?;
    if !data.is_empty() && !data.ends_with(&[0]) {
        return Err(invalid());
    }
    for record in data.split_inclusive(|b| *b == 0) {
        let mut row = &record[..record.len() - 1];
        if row.is_empty() {
            emit("GAP", None)?;
            continue;
        }
        emit(&format!("context={}", number(&mut row)?), None)?;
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
                    let site = sites
                        .get(&u32::try_from(id).map_err(|_| invalid())?)
                        .ok_or_else(invalid)?;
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
