//! AXTRACE4: build-local sites, process-wide even IDs and ring-local odd IDs.
use super::{active, ring::Ring, Row, Writer};
use std::{cell::RefCell, collections::HashMap, sync::Mutex, time::Instant};

pub const MAGIC4: &[u8; 8] = b"AXTRACE4";
pub(crate) const TABLE: u8 = 0x41;
pub(crate) const STANDALONE: u8 = 0x42;
pub const MAX_FIELDS: usize = 31;
const MAX_STATIC: usize = 1024;
const MAX_DYNAMIC: usize = 1024;
pub(crate) const REGION: usize = 100 * 1024;

#[derive(Clone, Copy, Debug)]
pub enum Value<'a> {
    Null,
    Bool(bool),
    Uint(u64),
    Sint(i64),
    F32(f32),
    F64(f64),
    Str(&'a str),
    Bytes(&'a [u8]),
}
impl Value<'_> {
    fn tag(&self) -> u8 {
        match self {
            Self::Null => 0,
            Self::Bool(_) => 1,
            Self::Uint(_) => 2,
            Self::Sint(_) => 3,
            Self::F32(_) => 4,
            Self::F64(_) => 5,
            Self::Str(_) => 6,
            Self::Bytes(_) => 7,
        }
    }
}

#[derive(Clone, Copy, Hash, PartialEq, Eq)]
pub(crate) struct Spec {
    pub build: u128,
    pub site: u32,
    pub shape: u128,
}

fn signature(tags: impl DoubleEndedIterator<Item = u8>) -> u128 {
    tags.rev().fold(1, |x, v| (x << 4) | u128::from(v))
}

static MODULES: Mutex<Vec<Spec>> = Mutex::new(Vec::new());

/// Register once on module load. IDs are never recycled. Local indices start at 1.
pub fn register_module(build: u128, sites: &[(u32, &[u8])]) -> Option<u32> {
    if build == 0 || sites.is_empty() || sites.len() > MAX_STATIC {
        return None;
    }
    let mut all = MODULES.lock().ok()?;
    let mut specs = Vec::with_capacity(sites.len());
    for &(site, tags) in sites {
        if site == 0 || tags.len() > MAX_FIELDS || tags.iter().any(|&t| t > 7) {
            return None;
        }
        specs.push(Spec {
            build,
            site,
            shape: signature(tags.iter().copied()),
        });
    }
    if let Some(base) = all.iter().position(|s| s.build == build) {
        return (all.get(base..base + sites.len()) == Some(specs.as_slice())
            && all.get(base + sites.len()).is_none_or(|s| s.build != build))
        .then_some(base as u32);
    }
    let base = all.len();
    if base + specs.len() > MAX_STATIC {
        return None;
    }
    all.extend(specs);
    Some(base as u32)
}

#[derive(Default)]
pub(crate) struct Cache {
    fixed: Vec<u128>,
    dynamic: HashMap<Spec, u32>,
    last: Option<(Spec, u32)>,
}

impl Cache {
    pub(crate) fn sync(&mut self, ring: &Ring) -> Option<()> {
        let all = MODULES.lock().ok()?;
        for spec in &all[self.fixed.len()..] {
            let id = 2 * (self.fixed.len() + 1) as u32;
            ring.describe(id, *spec)?;
            self.fixed.push(spec.shape);
        }
        Some(())
    }

    fn dynamic(&mut self, ring: &Ring, spec: Spec) -> Option<u32> {
        if let Some((last, id)) = self.last {
            if last == spec {
                return Some(id);
            }
        }
        let id = if let Some(&id) = self.dynamic.get(&spec) {
            id
        } else {
            if self.dynamic.len() >= MAX_DYNAMIC {
                // Escape ID. Preserve uncommon shapes without growing the table.
                return Some(0);
            }
            let id = 2 * self.dynamic.len() as u32 + 1;
            ring.describe(id, spec)?;
            self.dynamic.insert(spec, id);
            id
        };
        self.last = Some((spec, id));
        Some(id)
    }
}

pub(crate) struct Catalog {
    pub cache: RefCell<Cache>,
    pub start: Instant,
}

impl Writer {
    /// Publish one standalone record without a callback scope or context.
    pub fn write_fixed(&mut self, id: u32, values: &[Value<'_>]) {
        self.write_values(Source::Fixed(id), values);
    }
    pub fn write_dynamic(&mut self, build: u128, site: u32, values: &[Value<'_>]) {
        self.write_values(Source::Dynamic(build, site), values);
    }
    fn write_values(&mut self, source: Source, values: &[Value<'_>]) {
        let mut row = self.new_row(None);
        if row.typed(source, values).is_some() {
            row.byte(STANDALONE);
        } else {
            row.len = 0;
            row.byte(super::wire::TRUNCATED as u8);
            row.byte(super::wire::UNKNOWN);
        }
        row.byte(0);
        row.ring.publish(row.start + row.len as u64);
    }

    pub fn with_schemas(
        path: impl AsRef<std::path::Path>,
        capacity: usize,
    ) -> std::io::Result<Self> {
        let ring = Ring::create_v4(path.as_ref(), capacity)?;
        Ok(Self(std::rc::Rc::new(ring)))
    }
}

impl Row {
    // Encode directly into the ring. A zero delimiter must never appear inside an event.
    #[inline]
    fn octet(&mut self, byte: u8) -> Option<()> {
        if !self.reserve(2) {
            return None;
        }
        match byte {
            0 => {
                self.byte(255);
                self.byte(1);
            }
            255 => {
                self.byte(255);
                self.byte(2);
            }
            b => self.byte(b),
        }
        Some(())
    }
    #[inline]
    fn var(&mut self, mut n: u64) -> Option<()> {
        while n >= 128 {
            self.octet(n as u8 | 128)?;
            n >>= 7;
        }
        self.octet(n as u8)
    }
    fn binary(&mut self, bytes: &[u8]) -> Option<()> {
        for &byte in bytes {
            self.octet(byte)?;
        }
        Some(())
    }
    fn cell(&mut self, value: &Value<'_>) -> Option<()> {
        match *value {
            Value::Null => Some(()),
            Value::Bool(b) => self.octet(u8::from(b)),
            Value::Uint(n) => self.var(n),
            Value::Sint(n) => self.var(((n << 1) ^ (n >> 63)) as u64),
            Value::F32(x) => self.binary(&x.to_le_bytes()),
            Value::F64(x) => self.binary(&x.to_le_bytes()),
            Value::Str(s) => {
                self.var(s.len() as u64)?;
                self.binary(s.as_bytes())
            }
            Value::Bytes(b) => {
                self.var(b.len() as u64)?;
                self.binary(b)
            }
        }
    }
    fn typed(&mut self, source: Source, values: &[Value<'_>]) -> Option<()> {
        if values.len() > MAX_FIELDS {
            return None;
        }
        let catalog = self.ring.catalog.as_ref()?;
        let shape = signature(values.iter().map(Value::tag));
        let id = match source {
            Source::Fixed(id) => {
                if id == 0 || id % 2 != 0 {
                    return None;
                }
                let index = (id / 2 - 1) as usize;
                let mut cache = catalog.cache.borrow_mut();
                if index >= cache.fixed.len() {
                    cache.sync(&self.ring)?;
                }
                if *cache.fixed.get(index)? != shape {
                    return None;
                }
                id
            }
            Source::Dynamic(build, site) => {
                if build == 0 || site == 0 {
                    return None;
                }
                catalog
                    .cache
                    .borrow_mut()
                    .dynamic(&self.ring, Spec { build, site, shape })?
            }
        };
        let us = catalog.start.elapsed().as_micros() as u64;
        self.var(us)?;
        self.var(id.into())?;
        if id == 0 {
            let Source::Dynamic(build, site) = source else {
                return None;
            };
            self.binary(&build.to_le_bytes())?;
            self.var(site.into())?;
            self.binary(&shape.to_le_bytes())?;
        }
        for v in values {
            self.cell(v)?;
        }
        Some(())
    }
}

#[derive(Clone, Copy)]
enum Source {
    Fixed(u32),
    Dynamic(u128, u32),
}
fn emit(source: Source, values: &[Value<'_>]) {
    active(|row| {
        if !row.reserve(2) {
            return;
        }
        let before = row.len;
        row.byte(super::wire::FIELD as u8);
        row.byte(1); // Reserved field site in a callback scope.
        if row.typed(source, values).is_none() {
            row.len = before;
            row.truncated = true;
        }
    });
}

pub fn fixed(id: u32, values: &[Value<'_>]) {
    emit(Source::Fixed(id), values)
}
pub fn dynamic(build: u128, site: u32, values: &[Value<'_>]) {
    emit(Source::Dynamic(build, site), values)
}

use super::wire::{invalid, reference};
use std::io::{self, ErrorKind::InvalidData};

#[derive(Default)]
pub(crate) struct Table {
    epoch: u64,
    specs: HashMap<u32, Spec>,
}
impl Table {
    pub fn load(&mut self, mut bytes: &[u8]) -> io::Result<()> {
        self.specs.clear();
        self.epoch = reference(&mut bytes)?.try_into().map_err(|_| invalid())?;
        while !bytes.is_empty() {
            let id = reference(&mut bytes)?.try_into().map_err(|_| invalid())?;
            let build = reference(&mut bytes)?;
            let site = reference(&mut bytes)?.try_into().map_err(|_| invalid())?;
            let shape = reference(&mut bytes)?;
            let mut fields = shape;
            while fields > 1 {
                if fields < 16 || fields & 15 > 7 {
                    return Err(invalid());
                }
                fields >>= 4;
            }
            if id == 0
                || build == 0
                || site == 0
                || fields != 1
                || self.specs.len() >= MAX_DYNAMIC + MAX_STATIC
                || self.specs.insert(id, Spec { build, site, shape }).is_some()
            {
                return Err(invalid());
            }
        }
        Ok(())
    }

    pub fn render(
        &self,
        row: &mut &[u8],
        labels: &HashMap<(u128, u32), &str>,
    ) -> io::Result<String> {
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
        let mut shape = spec.shape;
        let mut fields = Vec::new();
        while shape > 1 {
            fields.push(render_cell(row, (shape & 15) as u8)?);
            shape >>= 4;
        }
        if shape != 1 {
            return Err(invalid());
        }
        let label = labels.get(&(spec.build, spec.site)).copied().unwrap_or("");
        Ok(format!(
            "ts_us={time} schema={id} build={:032x} site={} {} [{}]",
            spec.build,
            spec.site,
            label,
            fields.join(", ")
        ))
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
fn render_cell(data: &mut &[u8], tag: u8) -> io::Result<String> {
    Ok(match tag {
        0 => "null".into(),
        1 => match byte(data)? {
            0 => "false".into(),
            1 => "true".into(),
            _ => return Err(invalid()),
        },
        2 => format!("{}u", var(data)?),
        3 => {
            let n = var(data)?;
            ((n >> 1) as i64 ^ -((n & 1) as i64)).to_string()
        }
        4 => format!("{:?}f32", f32::from_le_bytes(little(data)?)),
        5 => format!("{:?}f64", f64::from_le_bytes(little(data)?)),
        6 | 7 => {
            let n = var(data)?;
            if n > data.len() as u64 {
                return Err(invalid());
            }
            let bytes = (0..n).map(|_| byte(data)).collect::<io::Result<Vec<_>>>()?;
            if tag == 6 {
                format!("{:?}", std::str::from_utf8(&bytes).map_err(|_| invalid())?)
            } else {
                format!("bytes{:02x?}", bytes)
            }
        }
        _ => return Err(invalid()),
    })
}

// Bounded independent frames. AXTRACE2 and AXTRACE3 archives remain readable.
pub fn compress(data: &[u8]) -> io::Result<Vec<u8>> {
    zstd::bulk::compress(data, 1)
}
pub fn unpack(data: &[u8]) -> io::Result<std::borrow::Cow<'_, [u8]>> {
    if !data.starts_with(&[0x28, 0xb5, 0x2f, 0xfd]) {
        return Ok(data.into());
    }
    let n = zstd::zstd_safe::get_frame_content_size(data)
        .map_err(|_| invalid())?
        .ok_or_else(invalid)?;
    if n > 64 * 1024 * 1024 {
        return Err(InvalidData.into());
    }
    Ok(zstd::bulk::decompress(data, n as usize)?.into())
}
