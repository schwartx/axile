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
        validate(n)?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(path)?;
        // Reserve backing storage before publishing the mapping (ENOSPC on first touch can SIGBUS).
        io::copy(
            &mut io::Read::take(io::repeat(0), (HEADER + n) as u64),
            &mut &file,
        )?;
        let ring = Self::map(file)?;
        ring.word(0).store(MAGIC, Release);
        Ok(ring)
    }
    fn map(file: std::fs::File) -> io::Result<Self> {
        let size =
            usize::try_from(file.metadata()?.len()).map_err(|_| io::ErrorKind::InvalidInput)?;
        validate(size.saturating_sub(HEADER))?;
        // Private fixed-length file. All shared accesses below are atomic.
        let map = unsafe { MmapOptions::new().len(size).map_mut(&file)? };
        Ok(Self {
            map,
            mask: size - HEADER - 1,
        })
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
}
impl Reader {
    pub fn open(path: impl AsRef<Path>) -> io::Result<Self> {
        let file = OpenOptions::new().read(true).write(true).open(path)?;
        let ring = Ring::map(file)?;
        if ring.word(0).load(Acquire) != MAGIC {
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
        })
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
        output.write_all(&self.bytes[from..])?;
        self.pos = end;
        Ok(self.bytes.len() - from)
    }
}
