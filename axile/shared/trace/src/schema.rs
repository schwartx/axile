//! AXTRACE4: one bounded dictionary per Ring, keyed by build, call and wire shape.
use super::{active, ring::Ring, wire, Row, Writer};
use std::{cell::RefCell, time::Instant};

pub(crate) use axile_trace_decoder::schema::{Spec, MAX_LAYOUTS, STANDALONE, TABLE};
pub use axile_trace_decoder::{MAGIC4, MAX_FIELDS};
pub(crate) const REGION: usize = 100 * 1024;

pub use axile_trace_site::Value;
const _: () = assert!(axile_trace_site::MAX_FIELDS == MAX_FIELDS);

fn signature(tags: impl DoubleEndedIterator<Item = u8>) -> u128 {
    tags.rev().fold(1, |x, v| (x << 4) | u128::from(v))
}

// Reserve once on the preparation thread. A collision compares the complete
// spec, and never associates a row with the wrong layout. At most half full.
pub(crate) struct Cache {
    slots: Box<[u16]>,
    specs: Vec<Spec>,
}

impl Default for Cache {
    fn default() -> Self {
        Self {
            slots: vec![0; 2 * MAX_LAYOUTS].into_boxed_slice(),
            specs: Vec::with_capacity(MAX_LAYOUTS),
        }
    }
}

impl Cache {
    #[inline]
    fn lookup(&mut self, ring: &Ring, spec: Spec) -> Option<u32> {
        let key = spec.site ^ (spec.build as u32) ^ (spec.shape as u32);
        let mut slot =
            (key.wrapping_mul(0x9e3779b9) >> (u32::BITS - (2 * MAX_LAYOUTS).ilog2())) as usize;
        loop {
            let id = self.slots[slot];
            if id == 0 {
                if self.specs.len() == MAX_LAYOUTS {
                    // AXTRACE4 escape: an uncommon shape still fits inline.
                    return Some(0);
                }
                let next = self.specs.len() + 1;
                ring.describe(next as u32, spec)?;
                self.specs.push(spec);
                self.slots[slot] = next as u16;
                return Some(next as u32);
            }
            if self.specs[usize::from(id) - 1] == spec {
                return Some(id.into());
            }
            slot = (slot + 1) & (self.slots.len() - 1);
        }
    }
}

pub(crate) struct Catalog {
    pub cache: RefCell<Cache>,
    pub start: Instant,
}

impl Writer {
    /// Publish one standalone record without a callback scope or context.
    pub fn write_dynamic(&mut self, build: u128, site: u32, values: &[Value<'_>]) {
        let mut row = self.new_row(None);
        if row.typed(build, site, values, false).is_some() {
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

// A field is committed to the active row only when every value fits.
// The bound already excludes the final identity and status trailer.
struct Payload<'a> {
    ring: &'a Ring,
    pos: u64,
    end: u64,
}

impl Payload<'_> {
    #[inline]
    fn byte(&mut self, value: u8) {
        self.ring.store(self.pos, value);
        self.pos += 1;
    }
    // Encode directly into the ring. A zero delimiter must never appear inside an event.
    #[inline]
    fn octet(&mut self, byte: u8) -> Option<()> {
        if self.end - self.pos < 2 {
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
}

impl Row {
    fn typed(&mut self, build: u128, site: u32, values: &[Value<'_>], scoped: bool) -> Option<()> {
        if self.truncated || values.len() > MAX_FIELDS {
            return None;
        }
        let catalog = self.ring.catalog.as_ref()?;
        let shape = signature(values.iter().map(Value::tag));
        if build == 0 || site == 0 {
            return None;
        }
        let id = catalog
            .cache
            .borrow_mut()
            .lookup(&self.ring, Spec { build, site, shape })?;
        let ticks = catalog.start.elapsed().as_nanos() as u64;
        let pos = self.start + self.len as u64;
        let mut data = Payload {
            ring: &self.ring,
            pos,
            end: pos + self.remaining() as u64,
        };
        let tag = wire::fact_tag(id);
        if scoped {
            if data.pos == data.end {
                return None;
            }
            data.byte(tag);
        }
        data.var(ticks)?;
        if !scoped || tag == wire::FACT as u8 {
            data.var(id.into())?;
        }
        if id == 0 {
            data.binary(&build.to_le_bytes())?;
            data.var(site.into())?;
            data.binary(&shape.to_le_bytes())?;
        }
        for v in values {
            data.cell(v)?;
        }
        self.len += (data.pos - pos) as usize;
        Some(())
    }
}

pub fn dynamic(build: u128, site: u32, values: &[Value<'_>]) {
    active(|row| {
        if row.typed(build, site, values, true).is_none() {
            row.truncated = true;
        }
    });
}

pub fn compress(data: &[u8]) -> std::io::Result<Vec<u8>> {
    zstd::bulk::compress(data, 1)
}
