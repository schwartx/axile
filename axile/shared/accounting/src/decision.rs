//! Borrow only the values already computed by the ledger. The runtime installs
//! a synchronous, in-memory sink around a driver step, never across an await.
use std::cell::Cell;

use axile_trace_site::{Layout, Value};
type Sink = fn(u64, &'static Layout, &[Value<'_>]);
thread_local! {
    static CURRENT: Cell<(u64, Option<Sink>)> = const { Cell::new((0, None)) };
}

#[must_use]
pub struct Scope(u64, Option<Sink>, std::marker::PhantomData<*mut ()>);
impl Drop for Scope {
    fn drop(&mut self) {
        CURRENT.set((self.0, self.1));
    }
}
pub fn observe(leg: u64, sink: Sink) -> Scope {
    let (old, prior) = CURRENT.replace((leg, Some(sink)));
    Scope(old, prior, std::marker::PhantomData)
}
pub(crate) fn leg(id: u64) -> Scope {
    let (old, sink) = CURRENT.get();
    CURRENT.set((if id == 0 { old } else { id }, sink));
    Scope(old, sink, std::marker::PhantomData)
}
pub fn current() -> u64 {
    CURRENT.get().0
}
pub(crate) fn emit(layout: &'static Layout, values: &[Value<'_>]) {
    if let (id, Some(sink)) = CURRENT.get() {
        sink(id, layout, values);
    }
}
