//! One writer per ring, one synchronous execution per record.
mod ring;
mod schema;
pub use schema::{compress, dynamic, fixed, register_module, unpack, Value, MAGIC4, MAX_FIELDS};
mod wire;
pub use ring::Reader;
use ring::{Ring, MAX};
use std::num::NonZeroU128;
use std::{
    cell::RefCell,
    io,
    path::Path,
    rc::Rc,
    sync::atomic::{AtomicU64, Ordering::Relaxed},
};
pub use wire::{decode, envelopes, scalar, visit, Bindings, Envelope, MAGIC};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Context {
    id: u64,
    leg: bool,
}
impl Context {
    pub fn id(self) -> u64 {
        self.id
    }
    pub fn current() -> Option<Self> {
        active(|row| row.context).flatten()
    }
    fn fresh() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self {
            id: NEXT.fetch_add(1, Relaxed),
            leg: false,
        }
    }
}
pub struct Writer(Rc<Ring>);

/// Only a uniquely owned, inactive writer can move between threads. Keep the
/// original mapping, monotonic byte position, clock and schema cache together.
pub struct ParkedWriter(Ring);

impl ParkedWriter {
    pub fn resume(self) -> Writer {
        Writer(Rc::new(self.0))
    }
}

impl Writer {
    pub fn park(self) -> Option<ParkedWriter> {
        Rc::try_unwrap(self.0).ok().map(ParkedWriter)
    }
}

struct Row {
    ring: Rc<Ring>,
    start: u64,
    len: usize,
    context: Option<Context>,
    conflict: bool,
    pending: Option<NonZeroU128>,
    truncated: bool,
    panic_site: u32,
    unwinding: bool,
}
thread_local! {
    static ACTIVE: RefCell<Option<Row>> = const { RefCell::new(None) };
}
#[inline]
fn active<T>(action: impl FnOnce(&mut Row) -> T) -> Option<T> {
    ACTIVE
        .try_with(|slot| {
            let mut slot = slot.try_borrow_mut().ok()?;
            let row = slot.as_mut()?;
            row.resume();
            Some(action(row))
        })
        .ok()
        .flatten()
}
impl Writer {
    pub fn create(path: impl AsRef<Path>, capacity: usize) -> io::Result<Self> {
        Ok(Self(Rc::new(Ring::create(path.as_ref(), capacity)?)))
    }
    /// Append an independent record. The source can be on another thread or in an older chunk.
    pub fn bind(&mut self, reference: NonZeroU128, leg: u64) {
        let Some(leg) = NonZeroU128::new(leg.into()) else {
            return;
        };
        let mut pos = self.0.begin();
        let mut push = |byte| {
            self.0.store(pos, byte);
            pos += 1;
        };
        write_nonzero(reference, &mut push);
        write_nonzero(leg, &mut push);
        push(wire::BIND);
        push(0);
        self.0.publish(pos);
    }
    pub fn record<T>(&mut self, run: impl FnOnce() -> T) -> T {
        self.start(None, false, run)
    }
    pub fn record_with<T>(&mut self, context: Context, run: impl FnOnce() -> T) -> T {
        self.start(Some(context), false, run)
    }
    /// Start an independent callback. Do not inherit a reentrant caller's identity.
    pub fn record_unbound<T>(&mut self, run: impl FnOnce() -> T) -> T {
        self.start(None, true, run)
    }
    fn new_row(&self, context: Option<Context>) -> Row {
        Row {
            ring: self.0.clone(),
            start: self.0.begin(),
            len: 0,
            context,
            conflict: false,
            pending: None,
            truncated: false,
            panic_site: 0,
            unwinding: false,
        }
    }
    fn start<T>(&mut self, context: Option<Context>, deferred: bool, run: impl FnOnce() -> T) -> T {
        let _finish = ACTIVE
            .try_with(|slot| {
                let mut active = slot.try_borrow_mut().ok()?;
                if let Some(outer) = active.as_mut() {
                    outer.resume();
                    if !deferred && (context.is_none() || context == outer.context) {
                        return None;
                    }
                }
                self.0.location().store(0, Relaxed);
                let row = self.new_row(context.or_else(|| (!deferred).then(Context::fresh)));
                // The outer Writer stays mutably borrowed, so this ring is distinct.
                Some(Finish(active.replace(row)))
            })
            .ok()
            .flatten();
        run()
    }
}
// Nonzero base-128 encoding, at most 19 bytes. No delimiter can occur in the body.
fn write_nonzero(reference: NonZeroU128, mut push: impl FnMut(u8)) {
    let mut id = reference.get();
    while id >= 128 {
        push(id as u8 | 128);
        id >>= 7;
    }
    push(id as u8);
}

/// Mark only an unresolved callback. Never let a Bind override a direct identity.
/// The random stream ID plus absolute byte position stays stable across ring wrap.
pub fn mark_pending(stream: NonZeroU128) -> Option<NonZeroU128> {
    active(|row| {
        if row.context.is_some() || row.conflict || !row.reserve(19) {
            return None;
        }
        let reference = NonZeroU128::new(stream.get().wrapping_add(row.start.into()))?;
        Some(*row.pending.get_or_insert(reference))
    })
    .flatten()
}

/// A conflicting second identity leaves the entire record unattributed.
pub fn bind_leg(id: u64) {
    active(|row| {
        if id == 0 || row.conflict {
            return;
        }
        let context = Context { id, leg: true };
        match row.context {
            Some(old) if !old.leg => (),
            Some(old) if old != context => {
                row.conflict = true;
                row.context = None;
            }
            _ => row.context = Some(context),
        }
    });
}

/// Suppress nested callbacks if no independent writer is available.
pub fn without_record<T>(body: impl FnOnce() -> T) -> T {
    struct Restore(Option<Row>);
    impl Drop for Restore {
        fn drop(&mut self) {
            ACTIVE.with(|slot| slot.replace(self.0.take()));
        }
    }
    let _restore = Restore(ACTIVE.with(RefCell::take));
    body()
}

struct Finish(Option<Row>);
impl Drop for Finish {
    fn drop(&mut self) {
        ACTIVE.with(|slot| {
            if let Some(mut row) = slot.replace(self.0.take()) {
                // Always leave room for truncation, unwind metadata, and the delimiter.
                if row.truncated {
                    row.byte(wire::TRUNCATED as u8)
                }
                if row.panic_site != 0 {
                    row.byte(wire::UNWIND as u8);
                    row.number(row.panic_site.into());
                }
                if std::thread::panicking() {
                    row.byte(wire::PANIC as u8);
                    row.ring.location().store(row.panic_site.into(), Relaxed);
                }
                // The last byte locates the context without parsing the events.
                match row.context {
                    None => {
                        if let Some(reference) = row.pending.filter(|_| !row.conflict) {
                            let start = row.len;
                            write_nonzero(reference, |byte| row.byte(byte));
                            row.byte(wire::PENDING | (row.len - start) as u8);
                        } else {
                            row.byte(wire::UNKNOWN);
                        }
                    }
                    Some(ctx) => {
                        let start = row.len;
                        row.number(ctx.id);
                        let size = (row.len - start) as u8;
                        row.byte(if ctx.leg { wire::LEG | size } else { size });
                    }
                }
                row.byte(0);
                row.ring.publish(row.start + row.len as u64);
            }
        })
    }
}
impl Row {
    // Normal execution has resumed after a caught panic. Keep its evidence
    // in sequence and leave the final unwind slot free for a later panic.
    fn resume(&mut self) {
        if self.unwinding && !std::thread::panicking() {
            self.unwinding = false;
            if self.reserve(6) {
                self.byte(wire::UNWIND as u8);
                self.number(self.panic_site.into());
                self.panic_site = 0;
            }
        }
    }
    fn byte(&mut self, b: u8) {
        self.ring.store(self.start + self.len as u64, b);
        self.len += 1
    }
    fn number(&mut self, mut n: u64) {
        while n >= 128 {
            self.byte(n as u8 | 128);
            n >>= 7
        }
        self.byte(n as u8)
    }
    fn reserve(&mut self, n: usize) -> bool {
        // Truncation + unwind + panic + u64 + footer + delimiter.
        let extra = if self.pending.is_some() { 9 } else { 0 };
        if n > MAX - 20 - extra - self.len {
            self.truncated = true
        }
        !self.truncated
    }
    fn site(&mut self, id: u32) {
        if self.reserve(5) {
            self.number(id.into())
        }
    }
}
#[doc(hidden)]
pub struct Guard(Option<(u64, u32)>);
impl Drop for Guard {
    fn drop(&mut self) {
        if let Some((previous, id)) = self.0 {
            active(|row| {
                if std::thread::panicking() && !row.unwinding {
                    row.unwinding = true;
                    row.panic_site = id;
                }
                row.ring.location().store(previous, Relaxed);
            });
        }
    }
}
#[doc(hidden)]
pub fn enter(id: u32) -> Guard {
    Guard(active(|row| {
        let loc = row.ring.location();
        let previous = loc.load(Relaxed);
        loc.store(id.into(), Relaxed);
        row.site(id);
        (previous, id)
    }))
}
#[doc(hidden)]
pub fn event(id: u32) {
    active(|row| row.site(id));
}

#[doc(hidden)]
pub fn value(id: u32, v: &(impl wire::Scalar + ?Sized)) {
    active(|row| {
        use std::fmt::Write;
        let mut field = wire::Field::default();
        if write!(&mut field, "{v}").is_err() {
            row.truncated = true;
            return;
        }
        let text = field.bytes();
        if row.reserve(8 + text.len()) {
            row.byte(wire::FIELD as u8);
            row.number(id.into());
            row.number(text.len() as u64 + 1);
            for &b in text {
                row.byte(if b == 0 { 255 } else { b })
            }
        }
    });
}

pub fn full() -> bool {
    active(|row| row.truncated).unwrap_or(true)
}
