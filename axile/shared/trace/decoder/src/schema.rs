use crate::{Field, Record};
use std::collections::HashMap;
pub const MAGIC4: &[u8; 8] = b"AXTRACE4";
pub const TABLE: u8 = 0x41;
pub const STANDALONE: u8 = 0x42;
pub const MAX_FIELDS: usize = 31;
pub const MAX_LAYOUTS: usize = 2048;
#[derive(Clone, Copy, Hash, PartialEq, Eq)]
pub struct Spec {
    pub build: u128,
    pub site: u32,
    pub shape: u128,
}

use super::wire::{invalid, reference};
use std::io;

pub(crate) fn descriptor(bytes: &mut &[u8]) -> io::Result<(u32, Spec)> {
    let id = reference(bytes)?.try_into().map_err(|_| invalid())?;
    let build = reference(bytes)?;
    let site = reference(bytes)?.try_into().map_err(|_| invalid())?;
    let shape = reference(bytes)?;
    let mut fields = shape;
    while fields > 1 {
        if fields < 16 || fields & 15 > 7 {
            return Err(invalid());
        }
        fields >>= 4;
    }
    if id == 0 || build == 0 || site == 0 || fields != 1 {
        return Err(invalid());
    }
    Ok((id, Spec { build, site, shape }))
}

#[derive(Default)]
pub(crate) struct Table {
    epoch: u64,
    specs: HashMap<u32, Spec>,
}
impl Table {
    pub fn load(&mut self, mut bytes: &[u8]) -> io::Result<()> {
        self.specs.clear();
        self.epoch = reference(&mut bytes)?.try_into().map_err(|_| invalid())?;
        if self.epoch == 0 {
            return Err(invalid());
        }
        while !bytes.is_empty() {
            let (id, spec) = descriptor(&mut bytes)?;
            if self.specs.len() >= MAX_LAYOUTS || self.specs.insert(id, spec).is_some() {
                return Err(invalid());
            }
        }
        Ok(())
    }

    pub(crate) fn header(&self, row: &mut &[u8]) -> io::Result<(u64, Spec)> {
        if self.epoch == 0 {
            return Err(invalid());
        }
        let time = self.epoch.checked_add(var(row)?).ok_or_else(invalid)?;
        let id = u32::try_from(var(row)?).map_err(|_| invalid())?;
        let spec = if id == 0 {
            let build = u128::from_le_bytes(little(row)?);
            let site = var(row)?.try_into().map_err(|_| invalid())?;
            let shape = u128::from_le_bytes(little(row)?);
            if build == 0 || site == 0 || shape == 0 {
                return Err(invalid());
            }
            Spec { build, site, shape }
        } else {
            *self.specs.get(&id).ok_or_else(invalid)?
        };
        Ok((time, spec))
    }
    pub(crate) fn skip_cells(&self, row: &mut &[u8], spec: Spec) -> io::Result<()> {
        cells::<false>(row, spec.shape).map(drop)
    }
    pub fn read(&self, row: &mut &[u8], scope: &str) -> io::Result<Record> {
        let (time, spec) = self.header(row)?;
        let fields = cells::<true>(row, spec.shape)?;
        Ok(Record {
            time,
            scope: scope.to_owned(),
            build: format!("{:032x}", spec.build),
            site: spec.site,
            fields,
            ..Default::default()
        })
    }
}
fn byte(data: &mut &[u8]) -> io::Result<u8> {
    let (&b, rest) = data.split_first().ok_or_else(invalid)?;
    *data = rest;
    if b != 255 {
        return Ok(b);
    }
    let (&code, rest) = rest.split_first().ok_or_else(invalid)?;
    *data = rest;
    match code {
        1 => Ok(0),
        2 => Ok(255),
        _ => Err(invalid()),
    }
}
fn var(data: &mut &[u8]) -> io::Result<u64> {
    let mut n = 0;
    for shift in (0..64).step_by(7) {
        let b = byte(data)?;
        if shift == 63 && b > 1 {
            return Err(invalid());
        }
        n |= u64::from(b & 127) << shift;
        if b < 128 {
            return Ok(n);
        }
    }
    Err(invalid())
}
fn little<const N: usize>(data: &mut &[u8]) -> io::Result<[u8; N]> {
    let mut bytes = [0; N];
    for b in &mut bytes {
        *b = byte(data)?;
    }
    Ok(bytes)
}

pub(crate) const TYPES: [&str; 8] = ["null", "bool", "u64", "i64", "f32", "f64", "str", "bytes"];

/// One scalar cursor for projection and presentation. In the projection
/// specialization the output stays empty and no scalar is formatted or copied.
fn cells<const READ: bool>(data: &mut &[u8], mut shape: u128) -> io::Result<Vec<Field>> {
    let mut fields = Vec::new();
    while shape > 1 {
        let tag = (shape & 15) as usize;
        shape >>= 4;
        let value = match tag {
            0 => READ.then(String::new),
            1 => {
                let flag = match byte(data)? {
                    0 => false,
                    1 => true,
                    _ => return Err(invalid()),
                };
                READ.then(|| flag.to_string())
            }
            2 | 3 => {
                let n = var(data)?;
                READ.then(|| {
                    if tag == 2 {
                        n.to_string()
                    } else {
                        ((n >> 1) as i64 ^ -((n & 1) as i64)).to_string()
                    }
                })
            }
            4 => {
                let bits = little(data)?;
                READ.then(|| format!("{:?}", f32::from_le_bytes(bits)))
            }
            5 => {
                let bits = little(data)?;
                READ.then(|| format!("{:?}", f64::from_le_bytes(bits)))
            }
            6 | 7 => {
                let n = usize::try_from(var(data)?).map_err(|_| invalid())?;
                if n > data.len() {
                    return Err(invalid());
                }
                let mut bytes = Vec::new();
                if READ {
                    bytes.reserve_exact(n);
                }
                for _ in 0..n {
                    let b = byte(data)?;
                    if READ {
                        bytes.push(b);
                    }
                }
                if !READ {
                    None
                } else if tag == 6 {
                    Some(String::from_utf8(bytes).map_err(|_| invalid())?)
                } else {
                    Some(format!("{bytes:?}"))
                }
            }
            _ => return Err(invalid()),
        };
        if let Some(value) = value {
            fields.push(Field(TYPES[tag].into(), value));
        }
    }
    if shape != 1 {
        return Err(invalid());
    }
    Ok(fields)
}
