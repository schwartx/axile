//! One writer per ring, one synchronous execution per record.
mod ring;
mod wire;
pub use axile_trace_macros::{trace_impl, trace_module, TraceVariant};
pub use ring::Reader;
use ring::{Ring, MAX};
use std::{
    cell::RefCell,
    io,
    path::Path,
    rc::Rc,
    sync::atomic::{AtomicU64, Ordering::Relaxed},
};
pub use wire::{decode, visit, MAGIC};

/// Reject duplicate module numbers in the build's manifest.
#[macro_export]
macro_rules! trace_map {
    ($($module:ident),+ $(,)?) => {{
        const _: () = {
            let keys = [$($module::TRACE_MODULE),+];
            let mut i = 0;
            while i < keys.len() {
                let mut j = 0;
                while j < i {
                    assert!(keys[i] != keys[j], "duplicate trace module");
                    j += 1;
                }
                i += 1;
            }
        };
        [$($module::TRACE_MAP),+].concat()
    }};
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Context(u64);
impl Context {
    pub fn id(self) -> u64 {
        self.0
    }
    pub fn current() -> Option<Self> {
        active(|row| row.context)
    }
    fn fresh() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self(NEXT.fetch_add(1, Relaxed))
    }
}
pub struct Writer(Rc<Ring>);
struct Row {
    ring: Rc<Ring>,
    start: u64,
    len: usize,
    context: Context,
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
    pub fn record<T>(&mut self, run: impl FnOnce() -> T) -> T {
        self.start(None, run)
    }
    pub fn record_with<T>(&mut self, context: Context, run: impl FnOnce() -> T) -> T {
        self.start(Some(context), run)
    }
    fn start<T>(&mut self, context: Option<Context>, run: impl FnOnce() -> T) -> T {
        let _finish = ACTIVE
            .try_with(|slot| {
                let mut active = slot.try_borrow_mut().ok()?;
                if let Some(outer) = active.as_mut() {
                    outer.resume();
                    if context.is_none_or(|id| id == outer.context) {
                        return None;
                    }
                }
                let start = self.0.begin();
                self.0.location().store(0, Relaxed);
                let context = context.unwrap_or_else(Context::fresh);
                let mut row = Row {
                    ring: self.0.clone(),
                    start,
                    len: 0,
                    context,
                    truncated: false,
                    panic_site: 0,
                    unwinding: false,
                };
                row.number(context.0);
                // The outer Writer stays mutably borrowed, so this ring is distinct.
                Some(Finish(active.replace(row)))
            })
            .ok()
            .flatten();
        run()
    }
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
        if n > MAX - 9 - self.len {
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
