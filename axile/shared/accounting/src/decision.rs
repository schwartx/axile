//! Borrow only the values already computed by the ledger. The runtime installs
//! a synchronous, in-memory sink around a driver step, never across an await.
use std::cell::Cell;

pub enum Decision<'a> {
    Target {
        symbol: &'a str,
        weight: f64,
        price: f64,
        unrounded: Option<f64>,
        target: Option<f64>,
        step: Option<f64>,
        reason: &'a str,
    },
    Tick {
        intent: u64,
        price: f64,
        tick: f64,
        aligned: f64,
        valid: bool,
    },
    Size {
        intent: u64,
        requested: Option<f64>,
        available: f64,
        step: Option<f64>,
        left: f64,
    },
    Piece {
        intent: u64,
        quantity: f64,
        price: f64,
        offset: &'a str,
        min: Option<f64>,
        notional: f64,
        closing: bool,
    },
    Split {
        intent: u64,
        count: usize,
        error: &'a str,
    },
    Rule {
        scope: &'a str,
        key: &'a str,
        rule: &'a str,
        used: i64,
        limit: i64,
        ticket: u64,
        block: bool,
        wait: i64,
    },
    Admission {
        ticket: u64,
        elapsed: i64,
        pending: bool,
        op: &'a str,
        symbol: &'a str,
        blocked: bool,
        delay: Option<i64>,
    },
    Chunks {
        intent: u64,
        amount: f64,
        capacity: f64,
        volume: f64,
        minimum: Option<u64>,
        maximum: Option<u64>,
    },
    Repair {
        order: &'a str,
        trades: bool,
        missing: bool,
        now: f64,
        next: f64,
        error: &'a str,
    },
    Dispatch {
        ticket: u64,
        allowed: bool,
        error: &'a str,
        retry: Option<f64>,
    },
}
type Sink = fn(u64, Decision<'_>);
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
pub(crate) fn emit(value: Decision<'_>) {
    if let (id, Some(sink)) = CURRENT.get() {
        sink(id, value);
    }
}
