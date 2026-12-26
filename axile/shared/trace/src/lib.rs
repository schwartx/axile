//! One writer per ring, one synchronous execution per record.
pub use axile_trace_site::{trace, Layout};
mod ring;
mod schema;
pub use axile_trace_decoder as decoder;
use decoder::wire;
pub use decoder::{envelopes, scalar, unpack, Bindings, Envelope};
pub use ring::Reader;
use ring::{Ring, MAX};
pub use schema::{compress, dynamic, Value, MAGIC4, MAX_FIELDS};
use std::num::NonZeroU128;
use std::{
    cell::RefCell,
    io,
    path::Path,
    rc::Rc,
    sync::atomic::{AtomicU64, Ordering::Relaxed},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Context {
    id: u64,
    leg: bool,
}
impl Context {
    pub fn id(self) -> u64 {
        self.id
    }
    /// Restore a previously captured identity in this process, never a writer.
    pub fn resume(id: std::num::NonZeroU64, leg: bool) -> Self {
        Self { id: id.get(), leg }
    }
    pub fn current() -> Option<Self> {
        active(|row| row.context).flatten()
    }
    pub fn fresh() -> Self {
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
            Some(action(row))
        })
        .ok()
        .flatten()
}
impl Writer {
    pub fn create(path: impl AsRef<Path>, capacity: usize) -> io::Result<Self> {
        Self::with_schemas(path, capacity)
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
        }
    }
    fn start<T>(&mut self, context: Option<Context>, deferred: bool, run: impl FnOnce() -> T) -> T {
        let _finish = ACTIVE
            .try_with(|slot| {
                let mut active = slot.try_borrow_mut().ok()?;
                if let Some(outer) = active.as_ref() {
                    if !deferred && (context.is_none() || context == outer.context) {
                        return None;
                    }
                }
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
                // Always leave room for truncation, panic metadata, and the delimiter.
                if row.truncated {
                    row.byte(wire::TRUNCATED as u8)
                }
                if std::thread::panicking() {
                    row.byte(wire::PANIC as u8);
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
    fn remaining(&self) -> usize {
        // Truncation + panic + encoded context/reference + footer + delimiter.
        let trailer = 4 + if self.pending.is_some() { 19 } else { 10 };
        MAX.saturating_sub(trailer + self.len)
    }
    fn reserve(&mut self, n: usize) -> bool {
        if n > self.remaining() {
            self.truncated = true
        }
        !self.truncated
    }
    fn marker(&mut self, tag: u8) {
        if self.reserve(1) {
            self.byte(tag)
        }
    }
    fn metadata(&mut self, tag: u8, text: &str) {
        // V4 routing strings are bounded by the owner protocol. No arbitrary
        // Display, free-form events or field ids are exposed to callers.
        if text.len() > 255 || text.as_bytes().contains(&0) {
            self.truncated = true;
            return;
        }
        if self.reserve(4 + text.len()) {
            self.byte(wire::FIELD as u8);
            self.byte(tag);
            self.number(text.len() as u64 + 1);
            for b in text.bytes() {
                self.byte(b)
            }
        }
    }

    fn owner(&mut self, tag: u8, account: i64, run: &str) {
        self.marker(tag);
        self.metadata(tag, itoa::Buffer::new().format(account));
        self.metadata(tag, run);
    }
}

pub fn full() -> bool {
    active(|row| row.truncated).unwrap_or(true)
}

/// Structural metadata is interpreted by the index, never by business rules.
pub fn owner(account: i64, run: &str) {
    active(|row| row.owner(wire::OWNER, account, run));
}

pub fn operation(account: i64, run: &str, kind: &str) {
    active(|row| {
        row.owner(wire::CONTEXT_OWNER, account, run);
        row.metadata(wire::CONTEXT_OWNER, kind);
    });
}

pub fn complete(missing: bool) {
    active(|row| {
        row.marker(if missing {
            wire::INCOMPLETE
        } else {
            wire::COMPLETE
        })
    });
}

pub fn truncate() {
    active(|row| row.truncated = true);
}
