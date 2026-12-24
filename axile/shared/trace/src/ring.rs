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
    sync::OnceLock,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

pub(crate) use axile_trace_decoder::wire::MAX_ROW as MAX;
const HEADER: usize = 4096;

/// Pair wall time with the monotonic clock once. A task can change rings
/// between writes. Independent samples can otherwise reverse their order.
/// Shift both origins by whole microseconds to keep each ring's deltas small.
fn time_base() -> io::Result<(u128, Instant)> {
    static ORIGIN: OnceLock<(u128, Instant)> = OnceLock::new();
    let &(epoch, start) = match ORIGIN.get() {
        Some(clock) => clock,
        None => {
            let wall = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_err(io::Error::other)?;
            let sample = (wall.as_micros().max(1), Instant::now());
            ORIGIN.get_or_init(|| sample)
        }
    };
    let us = start.elapsed().as_micros() as u64;
    Ok((epoch + u128::from(us), start + Duration::from_micros(us)))
}

pub(crate) struct Ring {
    map: MmapMut,
    // An exclusive lock distinguishes a retired stream without guessing from PID reuse.
    file: std::fs::File,
    mask: usize,
    pub(crate) catalog: Option<Catalog>,
}
// Allocate backing blocks without writing megabytes of zeroes on a short-lived
// process startup. Keep the portable write path on unsupported file systems.
fn reserve(mut file: &std::fs::File, size: u64) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        // SAFETY: the descriptor is live and the requested length fits off_t.
        let status = unsafe {
            libc::posix_fallocate(
                file.as_raw_fd(),
                0,
                size.try_into().map_err(|_| io::ErrorKind::InvalidInput)?,
            )
        };
        if status == 0 {
            return Ok(());
        }
        if !matches!(status, libc::EOPNOTSUPP | libc::ENOSYS | libc::EINVAL) {
            return Err(io::Error::from_raw_os_error(status));
        }
    }
    io::copy(&mut io::Read::take(io::repeat(0), size), &mut file)?;
    Ok(())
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
    pub(crate) fn create_v4(path: &Path, n: usize) -> io::Result<Self> {
        validate(n)?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(path)?;
        // Reserve backing storage before publishing the mapping (ENOSPC on first touch can SIGBUS).
        reserve(&file, (HEADER + n + REGION) as u64)?;
        file.try_lock().map_err(io::Error::from)?;
        let mut ring = Self::map(file)?;
        {
            let (epoch, start) = time_base()?;
            ring.catalog = Some(Catalog {
                cache: Default::default(),
                start,
            });
            ring.append_meta(&[epoch | crate::wire::PRECISE])
                .ok_or(io::ErrorKind::InvalidData)?;
        }
        ring.word(0).store(u64::from_le_bytes(*MAGIC4), Release);
        Ok(ring)
    }
    fn map(file: std::fs::File) -> io::Result<Self> {
        let size =
            usize::try_from(file.metadata()?.len()).map_err(|_| io::ErrorKind::InvalidInput)?;
        let data = size.saturating_sub(HEADER);
        let capacity = data.saturating_sub(REGION);
        validate(capacity)?;
        // Private fixed-length file. All shared accesses below are atomic.
        let map = unsafe { MmapOptions::new().len(size).map_mut(&file)? };
        Ok(Self {
            map,
            file,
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
        let magic = ring.word(0).load(Acquire).to_le_bytes();
        if magic != *MAGIC4 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "not an AXTRACE4 ring",
            ));
        }
        Ok(Self {
            ring,
            pos: 0,
            bytes: vec![],
            retry: false,
        })
    }
    pub fn magic(&self) -> &'static [u8; 8] {
        MAGIC4
    }
    /// A writer cannot be re-opened. Check the cursor again *after* acquiring the lease.
    pub fn retired(&self) -> bool {
        self.ring.file.try_lock().is_ok() && self.pos == self.ring.head().load(Acquire)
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
        {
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
