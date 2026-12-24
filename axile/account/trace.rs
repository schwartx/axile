//! 同步回报的 C++ 入口和 Rust 账本共用当前线程的未提交记录。
use axile_broker_abi::AxTraceBody;
use std::num::NonZeroU128;
use std::{
    cell::{Cell, RefCell},
    ffi::c_void,
    fs, io,
};

#[path = "trace_pool.rs"]
mod pool;
pub use pool::{prepare, stats};

thread_local! {
    static STREAM: Cell<Option<NonZeroU128>> = const { Cell::new(None) };
    static WRITER: RefCell<pool::Slot> = const { RefCell::new(pool::Slot::new()) };
    // 回调提交后再追加 Bind，不能覆盖尚未发布的 Record。
    static AFTER: RefCell<Vec<(NonZeroU128, u64)>> = const { RefCell::new(Vec::new()) };
}

pub(super) fn record<T>(site: u32, body: impl FnOnce() -> T) -> T {
    WRITER.with(|slot| {
        let Ok(mut slot) = slot.try_borrow_mut() else {
            return axile_trace::without_record(body);
        };
        match slot.writer() {
            Some(writer) => {
                let result = writer.record_unbound(|| {
                    if site != 0 {
                        axile_trace::event(site);
                    }
                    body()
                });
                AFTER.with(|after| {
                    for (reference, leg) in after.borrow_mut().drain(..) {
                        writer.bind(reference, leg);
                    }
                });
                result
            }
            None => {
                slot.lost_record();
                let result = axile_trace::without_record(body);
                // A callback can still settle earlier fills without a writer.
                AFTER.with(|after| {
                    let mut pending = after.borrow_mut();
                    slot.lost_binds(pending.len());
                    pending.clear();
                });
                result
            }
        }
    })
}

pub(crate) unsafe extern "C" fn scope(site: u32, body: AxTraceBody, data: *mut c_void) {
    if let Some(call) = body {
        record(site, || call(data));
    }
}

pub(super) fn report(site: u32, resolve: impl FnOnce() -> Option<u64>) {
    if !axile_trace::full() {
        axile_trace::event(site);
        if let Some(id) = resolve() {
            axile_trace::bind_leg(id);
        }
    }
}

pub(super) fn pending() -> Option<NonZeroU128> {
    if axile_trace::full() {
        return None;
    }
    axile_trace::mark_pending(STREAM.get()?)
}

pub(super) fn bind_resolved(mut resolved: Vec<(NonZeroU128, u64)>) {
    if resolved.is_empty() {
        return;
    }
    WRITER.with(|slot| match slot.try_borrow_mut() {
        Ok(mut slot) => {
            if let Some(writer) = slot.writer() {
                for (reference, leg) in resolved {
                    writer.bind(reference, leg);
                }
            } else {
                slot.lost_binds(resolved.len());
            }
        }
        Err(_) => AFTER.with(|after| {
            let mut after = after.borrow_mut();
            if after.is_empty() {
                *after = resolved;
            } else {
                after.append(&mut resolved);
            }
        }),
    });
}

// Each module reserves one contiguous range, including on reload.
pub(super) fn command_schema() -> u32 {
    static ID: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *ID.get_or_init(|| {
        let build = u128::from_str_radix(env!("TRACE_COMMANDS_BUILD"), 16).unwrap();
        axile_trace::register_module(
            build,
            &[
                (110, &[6, 2, 2, 1, 1, 5, 5, 6]),
                (114, &[6]),
                (115, &[6, 6, 6, 5, 5]),
                (116, &[6, 6, 6, 5, 5]),
                // 130 Target(symbol, weight, price, unrounded, target, step, reason, present_unrounded_target_step)
                (130, &[6, 5, 5, 5, 5, 5, 6, 2]),
                // 131 Tick(intent, price, tick, aligned, valid)
                (131, &[2, 5, 5, 5, 1]),
                // 132 Size(intent, requested, available, step, left, present_requested_step)
                (132, &[2, 5, 5, 5, 5, 2]),
                // 133 Piece(intent, quantity, price, offset, min, notional, closing, present_min)
                (133, &[2, 5, 5, 6, 5, 5, 1, 2]),
                // 134 Split(intent, count, error)
                (134, &[2, 2, 6]),
                // 135 Rule(scope, key, rule, used, limit, quota_ticket, block, wait_ms)
                (135, &[6, 6, 6, 3, 3, 2, 1, 3]),
                // 136 Admission(op, symbol, blocked, delay_ms, present_delay, quota_ticket, elapsed_ms, pending_permit)
                (136, &[6, 6, 1, 3, 2, 2, 3, 1]),
                // 137 Dispatch(ticket, allowed, error, retry, present_retry)
                (137, &[2, 1, 6, 5, 2]),
                // 138 Cancel(ticket, order, reserved)
                (138, &[2, 6, 1]),
                // 139 Sell(available, quantity)
                (139, &[5, 5]),
                // 140 Bounds(price, tick, lower, upper, valid)
                (140, &[5, 5, 5, 5, 1]),
                // 141 Failure(ticket, code, status)
                (141, &[2, 6, 3]),
                // 142 Rejected(run, symbol, weight, reason)
                (142, &[6, 6, 5, 6]),
                // 143 Volume(quantity, market, min, max, cap, present_min_max_cap)
                (143, &[5, 1, 2, 2, 2, 2]),
                // 144 Valuation(strike, underlying, valuable)
                (144, &[5, 5, 1]),
                // 145 Chunks(intent, amount, capacity, volume, minimum, maximum, present_minimum_maximum)
                (145, &[2, 5, 5, 5, 2, 2, 2]),
                // 146 Repair(order, trades, missing, now, next, error)
                (146, &[6, 1, 1, 5, 5, 6]),
            ],
        )
        .map_or(0, |base| 2 * (base + 1))
    })
}

// Adapters with a native callback scope have already emitted the report.
// Other adapters get a single host record, also eligible for deferred Bind.
pub(super) fn callback<T>(fields: impl FnOnce(), body: impl FnOnce() -> T) -> T {
    if !axile_trace::full() {
        return body();
    }
    record(0, || {
        if !axile_trace::full() {
            fields();
        }
        body()
    })
}

pub fn diagnostic(site: u32, message: std::fmt::Arguments<'_>) {
    record(site, || {
        if !axile_trace::full() {
            let schema = command_schema();
            if schema != 0 {
                let text = message.to_string();
                axile_trace::fixed(schema + 2, &[axile_trace::Value::Str(&text)]);
            }
        }
    });
}

pub fn invalid_values() {
    record(0, || axile_trace::event(1));
}

pub fn leg_values(id: u64, build: u128, site: u32, values: &[axile_trace::Value<'_>]) {
    WRITER.with(|slot| {
        let Ok(mut slot) = slot.try_borrow_mut() else {
            return;
        };
        let fresh = slot.active.is_none();
        let Some(writer) = slot.writer() else {
            slot.lost_record();
            return;
        };
        writer.record_unbound(|| {
            axile_trace::bind_leg(id);
            axile_trace::dynamic(build, site, values);
        });
        if fresh {
            slot.share_if_scarce();
        }
    });
}

pub fn dynamic(build: u128, site: u32, values: &[axile_trace::Value<'_>]) {
    if !axile_trace::full() {
        axile_trace::dynamic(build, site, values);
        return;
    }
    WRITER.with(|slot| {
        if let Ok(mut slot) = slot.try_borrow_mut() {
            if let Some(writer) = slot.writer() {
                writer.write_dynamic(build, site, values);
            } else {
                slot.lost_record();
            }
        }
    });
}

use axile_broker_abi::{AxStr, AxTraceLayout, AxTraceLayouts, AxTraceValue};

// All pointers below are borrowed only for the synchronous call.
unsafe fn bytes(s: &AxStr) -> Option<&[u8]> {
    if s.len == 0 {
        return Some(&[]);
    }
    if s.data.is_null() || s.len > isize::MAX as usize {
        return None;
    }
    Some(std::slice::from_raw_parts(s.data, s.len))
}

unsafe extern "C" fn emit(id: u32, layout: *const AxTraceLayout, fields: *const AxTraceValue) {
    use axile_trace::Value::*;
    let Some(layout) = layout.as_ref() else {
        return;
    };
    if layout.types.len > axile_trace::MAX_FIELDS || fields.is_null() {
        return;
    }
    let Some(tags) = bytes(&layout.types) else {
        return;
    };
    let mut values = [Null; axile_trace::MAX_FIELDS];
    for (i, &tag) in tags.iter().enumerate() {
        let v = &*fields.add(i);
        values[i] = match tag {
            0 => Null,
            1 if v.bits < 2 => Bool(v.bits != 0),
            2 => Uint(v.bits),
            3 => Sint(v.bits as i64),
            4 => F32(f32::from_bits(v.bits as u32)),
            5 => F64(f64::from_bits(v.bits)),
            6 => {
                if let Ok(s) = v.data.text() {
                    Str(s)
                } else {
                    return;
                }
            }
            7 => {
                if let Some(b) = bytes(&v.data) {
                    Bytes(b)
                } else {
                    return;
                }
            }
            _ => return,
        };
    }
    let values = &values[..tags.len()];
    if axile_trace::full() {
        // Queries run outside the push callback. A borrowed writer here means
        // the active record is already truncated, never split that record.
        WRITER.with(|slot| {
            if let Ok(mut slot) = slot.try_borrow_mut() {
                if let Some(writer) = slot.writer() {
                    let leg = axile_accounting::decision::current();
                    if leg == 0 {
                        writer.write_fixed(id, values);
                    } else {
                        writer.record_unbound(|| {
                            axile_trace::bind_leg(leg);
                            axile_trace::fixed(id, values);
                        });
                    }
                }
            }
        });
    } else {
        axile_trace::fixed(id, values);
    }
}

pub(crate) unsafe fn install(lib: &libloading::Library, path: &std::path::Path) {
    use sha2::{Digest, Sha256};
    let Ok(query) = lib.get::<AxTraceLayouts>(b"axile_broker_schemas_v1\0") else {
        return;
    };
    let Some(query) = *query else { return };
    let mut count = 0;
    let mut ready = None;
    let ptr = query(&mut count, &mut ready);
    let Some(ready) = ready else { return };
    if ptr.is_null() || count == 0 || count > 1024 {
        return;
    }
    let mut sites = Vec::with_capacity(count);
    for desc in std::slice::from_raw_parts(ptr, count) {
        let Some(types) = bytes(&desc.types) else {
            return;
        };
        sites.push((desc.site, types));
    }
    let Ok(mut file) = fs::File::open(path) else {
        return;
    };
    let mut hash = Sha256::new();
    if io::copy(&mut file, &mut hash).is_err() {
        return;
    }
    let build = u128::from_be_bytes(hash.finalize()[..16].try_into().unwrap());
    if let Some(base) = axile_trace::register_module(build, &sites) {
        ready(base, Some(emit));
    }
}

// Set up the ring before taking ledger or quota locks. Inside the observer
// only use the existing writer, including when tracing is disabled.
pub(super) fn observe(leg: u64) -> axile_accounting::decision::Scope {
    WRITER.with(|slot| {
        if let Ok(mut slot) = slot.try_borrow_mut() {
            slot.writer();
        }
    });
    axile_accounting::decision::observe(leg, ledger_decision)
}

fn ledger_decision(leg: u64, event: axile_accounting::decision::Decision<'_>) {
    use axile_accounting::decision::Decision::*;
    use axile_trace::Value::*;
    match event {
        Chunks {
            intent,
            amount,
            capacity,
            volume,
            minimum,
            maximum,
        } => decision(
            leg,
            145,
            &[
                Uint(intent),
                F64(amount),
                F64(capacity),
                F64(volume),
                Uint(minimum.unwrap_or_default()),
                Uint(maximum.unwrap_or_default()),
                Uint(u64::from(minimum.is_some()) | (u64::from(maximum.is_some()) << 1)),
            ],
        ),
        Repair {
            order,
            trades,
            missing,
            now,
            next,
            error,
        } => decision(
            leg,
            146,
            &[
                Str(order),
                Bool(trades),
                Bool(missing),
                F64(now),
                F64(next),
                Str(error),
            ],
        ),
        Target {
            symbol,
            weight,
            price,
            unrounded,
            target,
            step,
            reason,
        } => decision(
            leg,
            130,
            &[
                Str(symbol),
                F64(weight),
                F64(price),
                F64(unrounded.unwrap_or_default()),
                F64(target.unwrap_or_default()),
                F64(step.unwrap_or_default()),
                Str(reason),
                Uint(
                    u64::from(unrounded.is_some())
                        | (u64::from(target.is_some()) << 1)
                        | (u64::from(step.is_some()) << 2),
                ),
            ],
        ),
        Tick {
            intent,
            price,
            tick,
            aligned,
            valid,
        } => decision(
            leg,
            131,
            &[
                Uint(intent),
                F64(price),
                F64(tick),
                F64(aligned),
                Bool(valid),
            ],
        ),
        Size {
            intent,
            requested,
            available,
            step,
            left,
        } => decision(
            leg,
            132,
            &[
                Uint(intent),
                F64(requested.unwrap_or_default()),
                F64(available),
                F64(step.unwrap_or_default()),
                F64(left),
                Uint(u64::from(requested.is_some()) | (u64::from(step.is_some()) << 1)),
            ],
        ),
        Piece {
            intent,
            quantity,
            price,
            offset,
            min,
            notional,
            closing,
        } => decision(
            leg,
            133,
            &[
                Uint(intent),
                F64(quantity),
                F64(price),
                Str(offset),
                F64(min.unwrap_or_default()),
                F64(notional),
                Bool(closing),
                Uint(u64::from(min.is_some())),
            ],
        ),
        Split {
            intent,
            count,
            error,
        } => decision(leg, 134, &[Uint(intent), Uint(count as u64), Str(error)]),
        Rule {
            scope,
            key,
            rule,
            used,
            limit,
            ticket,
            block,
            wait,
        } => decision(
            leg,
            135,
            &[
                Str(scope),
                Str(key),
                Str(rule),
                Sint(used),
                Sint(limit),
                Uint(ticket),
                Bool(block),
                Sint(wait),
            ],
        ),
        Admission {
            ticket,
            elapsed,
            pending,
            op,
            symbol,
            blocked,
            delay,
        } => decision(
            leg,
            136,
            &[
                Str(op),
                Str(symbol),
                Bool(blocked),
                Sint(delay.unwrap_or_default()),
                Uint(u64::from(delay.is_some())),
                Uint(ticket),
                Sint(elapsed),
                Bool(pending),
            ],
        ),
        Dispatch {
            ticket,
            allowed,
            error,
            retry,
        } => decision(
            leg,
            137,
            &[
                Uint(ticket),
                Bool(allowed),
                Str(error),
                F64(retry.unwrap_or_default()),
                Uint(u64::from(retry.is_some())),
            ],
        ),
    }
}

pub(super) fn decision(leg: u64, site: u32, values: &[axile_trace::Value<'_>]) {
    WRITER.with(|slot| {
        let Ok(mut slot) = slot.try_borrow_mut() else {
            return;
        };
        let Some(writer) = slot.active.as_mut() else {
            slot.lost_record();
            return;
        };
        let base = command_schema();
        if base == 0 {
            return;
        }
        let schema = base + 2 * (4 + site - 130);
        writer.record_unbound(|| {
            axile_trace::bind_leg(if leg == 0 {
                axile_accounting::decision::current()
            } else {
                leg
            });
            axile_trace::fixed(schema, values);
        });
    })
}
