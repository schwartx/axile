use crate::schema::{Catalog, Spec, MAGIC4, REGION};
use memmap2::{MmapMut, MmapOptions};
use std::{
    fs::OpenOptions,
    io::{self, Write},
    path::Path,
    sync::atomic::{
        fence, AtomicU64, AtomicU8,
        Ordering::{Acquire, Relaxed, Release},
    },
};

pub(crate) const MAX: usize = 4096;
const HEADER: usize = 4096;
const MAGIC: u64 = u64::from_le_bytes(*crate::MAGIC);
pub(crate) struct Ring {
    map: MmapMut,
    mask: usize,
    pub(crate) catalog: Option<Catalog>,
}
fn validate(n: usize) -> io::Result<()> {
    if n < 2 * MAX || !n.is_power_of_two() || n > isize::MAX as usize - HEADER {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid trace capacity",
        ));
    }
    Ok(())
}
impl Ring {
    pub(crate) fn create(path: &Path, n: usize) -> io::Result<Self> {
        Self::allocate(path, n, false)
    }
    pub(crate) fn create_v4(path: &Path, n: usize) -> io::Result<Self> {
        Self::allocate(path, n, true)
    }
    fn allocate(path: &Path, n: usize, typed: bool) -> io::Result<Self> {
        validate(n)?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(path)?;
        // Reserve backing storage before publishing the mapping (ENOSPC on first touch can SIGBUS).
        io::copy(
            &mut io::Read::take(
                io::repeat(0),
                (HEADER + n + if typed { REGION } else { 0 }) as u64,
            ),
            &mut &file,
        )?;
        let mut ring = Self::map(file)?;
        if typed {
            let epoch = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_err(io::Error::other)?
                .as_micros();
            ring.catalog = Some(Catalog {
                cache: Default::default(),
                start: std::time::Instant::now(),
            });
            ring.append_meta(&[epoch.max(1)])
                .ok_or(io::ErrorKind::InvalidData)?;
            ring.catalog
                .as_ref()
                .unwrap()
                .cache
                .borrow_mut()
                .sync(&ring)
                .ok_or(io::ErrorKind::InvalidData)?;
        }
        ring.word(0).store(
            if typed {
                u64::from_le_bytes(*MAGIC4)
            } else {
                MAGIC
            },
            Release,
        );
        Ok(ring)
    }
    fn map(file: std::fs::File) -> io::Result<Self> {
        let size =
            usize::try_from(file.metadata()?.len()).map_err(|_| io::ErrorKind::InvalidInput)?;
        let data = size.saturating_sub(HEADER);
        let capacity = if data.is_power_of_two() {
            data
        } else {
            data.saturating_sub(REGION)
        };
        validate(capacity)?;
        // Private fixed-length file. All shared accesses below are atomic.
        let map = unsafe { MmapOptions::new().len(size).map_mut(&file)? };
        Ok(Self {
            map,
            mask: capacity - 1,
            catalog: None,
        })
    }
    fn meta(&self, offset: usize) -> &AtomicU8 {
        let i = HEADER + self.mask + 1 + offset;
        assert!(i < self.map.len());
        unsafe { &*self.map.as_ptr().add(i).cast::<AtomicU8>() }
    }
    // Publish an entire descriptor before a record referencing it can become visible.
    fn append_meta(&self, values: &[u128]) -> Option<()> {
        let mut offset = self.word(192).load(Relaxed) as usize;
        for &n in values {
            crate::write_nonzero(std::num::NonZeroU128::new(n)?, |b| {
                if offset < REGION {
                    self.meta(offset).store(b, Relaxed);
                }
                offset += 1;
            });
        }
        if offset > REGION {
            return None;
        }
        self.word(192).store(offset as u64, Release);
        Some(())
    }
    pub(crate) fn describe(&self, id: u32, spec: Spec) -> Option<()> {
        self.append_meta(&[id.into(), spec.build, spec.site.into(), spec.shape])
    }
    fn word(&self, offset: usize) -> &AtomicU64 {
        // Page aligned mapping; only disjoint aligned words in the header.
        unsafe { &*self.map.as_ptr().add(offset).cast::<AtomicU64>() }
    }
    pub(crate) fn location(&self) -> &AtomicU64 {
        self.word(128)
    }
    fn head(&self) -> &AtomicU64 {
        self.word(64)
    }
    fn byte(&self, i: u64) -> &AtomicU8 {
        // mask keeps the address in the data area.
        unsafe {
            &*self
                .map
                .as_ptr()
                .add(HEADER + ((i as usize) & self.mask))
                .cast::<AtomicU8>()
        }
    }
    pub(crate) fn begin(&self) -> u64 {
        let pos = self.head().load(Relaxed);
        // Overwriting a retired byte must expose the preceding publication to readers.
        fence(Release);
        pos
    }
    pub(crate) fn store(&self, i: u64, x: u8) {
        self.byte(i).store(x, Relaxed)
    }
    pub(crate) fn publish(&self, n: u64) {
        self.head().store(n, Release)
    }
}

pub struct Reader {
    ring: Ring,
    pos: u64,
    bytes: Vec<u8>,
    retry: bool,
    magic: &'static [u8; 8],
}
impl Reader {
    pub fn open(path: impl AsRef<Path>) -> io::Result<Self> {
        let file = OpenOptions::new().read(true).write(true).open(path)?;
        let ring = Ring::map(file)?;
        let magic = ring.word(0).load(Acquire).to_le_bytes();
        let typed = magic == *MAGIC4;
        if ring.map.len() != HEADER + ring.mask + 1 + if typed { REGION } else { 0 }
            || (!typed && magic != *crate::MAGIC && magic != *crate::wire::LEGACY)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "not an initialized trace ring",
            ));
        }
        Ok(Self {
            ring,
            pos: 0,
            bytes: vec![],
            retry: false,
            magic: if typed {
                MAGIC4
            } else if magic == *crate::MAGIC {
                crate::MAGIC
            } else {
                crate::wire::LEGACY
            },
        })
    }
    pub fn magic(&self) -> &'static [u8; 8] {
        self.magic
    }
    pub fn position(&self) -> u64 {
        self.pos
    }
    pub fn resume(&mut self, pos: u64) -> io::Result<()> {
        if pos > self.ring.head().load(Acquire) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        self.pos = pos;
        Ok(())
    }
    pub fn location(&self) -> u64 {
        self.ring.location().load(Relaxed)
    }
    /// Copy a snapshot. An empty record indicates a gap. Returns bytes written.
    pub fn drain(&mut self, output: &mut impl Write) -> io::Result<usize> {
        let ring = &self.ring;
        let end = ring.head().load(Acquire);
        if end == self.pos {
            return Ok(0);
        }
        // Leave one unpublished record free for the writer.
        let safe = (ring.mask + 1 - MAX) as u64;
        // After racing the writer, leave enough slack for another copy.
        let window = if self.retry { safe / 2 } else { safe };
        let start = self.pos.max(end.saturating_sub(window));
        self.bytes.clear();
        self.bytes
            .extend((start..end).map(|i| ring.byte(i).load(Relaxed)));
        fence(Acquire);
        if ring.head().load(Acquire).saturating_sub(start) > safe {
            self.retry = true;
            return Ok(0);
        }
        self.retry = false;
        let from = if start != self.pos {
            // Discard partial prefix, retaining its delimiter as a gap marker.
            self.bytes
                .iter()
                .position(|&b| b == 0)
                .ok_or(io::ErrorKind::InvalidData)?
        } else {
            0
        };
        if self.magic == MAGIC4 {
            let size = ring.word(192).load(Acquire);
            if !(1..=REGION as u64).contains(&size) {
                return Err(io::ErrorKind::InvalidData.into());
            }
            let mut table = Vec::with_capacity(size as usize + 2);
            table.extend((0..size as usize).map(|i| ring.meta(i).load(Relaxed)));
            table.extend([crate::schema::TABLE, 0]);
            output.write_all(&table)?;
        }
        output.write_all(&self.bytes[from..])?;
        self.pos = end;
        Ok(self.bytes.len() - from)
    }
}
