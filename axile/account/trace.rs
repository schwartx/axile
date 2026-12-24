//! 同步回报的 C++ 入口和 Rust 账本共用当前线程的未提交记录。
use axile_broker_abi::AxTraceBody;
use std::num::NonZeroU128;
use std::{
    cell::{Cell, RefCell},
    ffi::c_void,
};

mod operation;
#[path = "trace_pool.rs"]
mod pool;
pub use operation::{lost, Operation};
pub(super) use pool::prepare_probe;
pub use pool::{prepare, stats};

thread_local! {
    static STREAM: Cell<Option<NonZeroU128>> = const { Cell::new(None) };
    static WRITER: RefCell<pool::Slot> = const { RefCell::new(pool::Slot::new()) };
    // 回调提交后再追加 Bind，不能覆盖尚未发布的 Record。
    static AFTER: RefCell<Vec<(NonZeroU128, u64)>> = const { RefCell::new(Vec::new()) };
}

pub fn record<T>(body: impl FnOnce() -> T) -> T {
    WRITER.with(|slot| {
        let Ok(mut slot) = slot.try_borrow_mut() else {
            return axile_trace::without_record(body);
        };
        let fresh = slot.active.is_none();
        match slot.writer() {
            Some(writer) => {
                let result = writer.record_unbound(body);
                AFTER.with(|after| {
                    for (reference, leg) in after.borrow_mut().drain(..) {
                        writer.bind(reference, leg);
                    }
                });
                if fresh {
                    slot.share_if_scarce();
                }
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

pub(crate) unsafe extern "C" fn scope(body: AxTraceBody, data: *mut c_void) {
    if let Some(call) = body {
        record(|| call(data));
    }
}

pub(super) fn report(resolve: impl FnOnce() -> Option<u64>, facts: impl FnOnce()) {
    if !axile_trace::full() {
        facts();
        if let Some(id) = resolve() {
            axile_trace::bind_leg(id);
        }
    }
}

pub(super) fn owner(leg: u64, account: i64, run: &str) {
    record(|| {
        axile_trace::bind_leg(leg);
        axile_trace::owner(account, run);
    });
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

pub(super) fn callback<T>(fields: impl FnOnce(), body: impl FnOnce() -> T) -> T {
    let _scope = axile_accounting::decision::observe(0, ledger_decision);
    if !axile_trace::full() {
        return body();
    }
    record(|| {
        if !axile_trace::full() {
            fields();
        }
        body()
    })
}

pub const BUILD: &str = env!("AXILE_TRACE_BUILD");
fn build() -> u128 {
    static IDENTITY: std::sync::OnceLock<u128> = std::sync::OnceLock::new();
    *IDENTITY.get_or_init(|| u128::from_str_radix(BUILD, 16).unwrap_or_default())
}

/// Consume only typed values from the compiler. The observer keeps the order's
/// leg even if the command is running inside another operation.
pub fn trace_sink(layout: &'static axile_trace::Layout, values: &[axile_trace::Value<'_>]) {
    let write = || dynamic(build(), layout.id(), values);
    if values.is_empty()
        && axile_trace::full()
        && Operation::current().is_none()
        && axile_accounting::decision::current() == 0
    {
        Operation::start(0, "background").run(write);
    } else {
        write();
    }
}

pub(super) fn assets<T>(result: &super::Result<T>) {
    if let Err(e) = result {
        // @trace $资产核对失败
        trace!(
            e.code,
            broker = e.details["error_id"].as_i64(),
            until = e.details["limited_until"].as_i64()
        );
    } else {
        // @trace 账户资产核对通过
        trace!();
    }
}

pub fn invalid_values() {
    operation::lost();
    axile_trace::truncate();
}

pub fn leg_values(id: u64, build: u128, site: u32, values: &[axile_trace::Value<'_>]) {
    WRITER.with(|slot| {
        let Ok(mut slot) = slot.try_borrow_mut() else {
            return;
        };
        slot.emit(|writer| {
            writer.record_unbound(|| {
                axile_trace::bind_leg(id);
                axile_trace::dynamic(build, site, values);
            });
        });
    });
}

pub fn dynamic(build: u128, site: u32, values: &[axile_trace::Value<'_>]) {
    if !axile_trace::full() {
        axile_trace::dynamic(build, site, values);
        return;
    }
    WRITER.with(|slot| {
        if let Ok(mut slot) = slot.try_borrow_mut() {
            slot.emit(|writer| {
                operation::write(writer, axile_accounting::decision::current(), || {
                    axile_trace::dynamic(build, site, values)
                });
            });
        } else {
            lost();
        }
    });
}

use axile_broker_abi::{
    AxStr, AxTraceContext, AxTraceLayout, AxTraceLink, AxTraceTask, AxTraceValue,
};

/// Independent native work may span several SDK threads. Its id belongs to
/// the host's Context namespace. Never keep a reference to the caller.
unsafe extern "C" fn open_task(host: *mut c_void) -> AxTraceTask {
    let Some(account) = host
        .cast::<super::broker::Host>()
        .as_ref()
        .and_then(|h| h.trace_account())
    else {
        return AxTraceTask::default();
    };
    let context = axile_trace::Context::fresh();
    let run = super::id();
    if !context_record(context, || {
        axile_trace::operation(account, &run, "maintenance")
    }) {
        return AxTraceTask::default();
    }
    AxTraceTask {
        context: context.id(),
        complete: Some(complete_task),
    }
}

unsafe extern "C" fn complete_task(context: u64) {
    if let Some(id) = std::num::NonZeroU64::new(context) {
        context_record(axile_trace::Context::resume(id, false), || {
            axile_trace::complete(false)
        });
    }
}

fn context_record(owner: axile_trace::Context, write: impl FnOnce()) -> bool {
    WRITER.with(|slot| {
        let Ok(mut slot) = slot.try_borrow_mut() else {
            return false;
        };
        slot.emit(|writer| writer.record_with(owner, write))
    })
}

unsafe extern "C" fn capture() -> AxTraceContext {
    let leg = axile_accounting::decision::current();
    let context = if leg == 0 {
        Operation::current().map_or(0, |op| op.context().id())
    } else {
        0
    };
    AxTraceContext { context, leg }
}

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

unsafe extern "C" fn emit(
    hi: u64,
    lo: u64,
    layout: *const AxTraceLayout,
    fields: *const AxTraceValue,
) -> bool {
    use axile_trace::Value::*;
    let Some(layout) = layout.as_ref() else {
        return false;
    };
    if layout.types.len > axile_trace::MAX_FIELDS || fields.is_null() {
        return false;
    }
    let Some(tags) = bytes(&layout.types) else {
        return false;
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
                    return false;
                }
            }
            7 => {
                if let Some(b) = bytes(&v.data) {
                    Bytes(b)
                } else {
                    return false;
                }
            }
            _ => return false,
        };
    }
    let build = (u128::from(hi) << 64) | u128::from(lo);
    let fields = &values[..tags.len()];
    let AxTraceContext { context, leg } = layout.owner;
    let Some(id) = std::num::NonZeroU64::new(context | leg) else {
        dynamic(build, layout.site, fields);
        return true;
    };
    if context != 0 && leg != 0 {
        return false;
    }
    let owner = axile_trace::Context::resume(id, leg != 0);
    context_record(owner, || axile_trace::dynamic(build, layout.site, fields))
}

pub(crate) unsafe fn install(lib: &libloading::Library) -> Option<()> {
    let identity = (*lib
        .get::<axile_broker_abi::AxTraceBuild>(b"axile_broker_trace_build_v1\0")
        .ok()?)?;
    let id = identity();
    if id.len != 32 {
        return None;
    }
    let build = NonZeroU128::new(u128::from_str_radix(id.text().ok()?, 16).ok()?)?.get();
    let connect = (*lib
        .get::<AxTraceLink>(b"axile_broker_trace_link_v1\0")
        .ok()?)?;
    connect(
        (build >> 64) as u64,
        build as u64,
        Some(emit),
        Some(scope),
        Some(capture),
        Some(open_task),
    );
    Some(())
}

// Set up the ring before taking ledger or quota locks. Inside the observer
// only use the existing writer, including when tracing is disabled.
pub fn observe(leg: u64) -> axile_accounting::decision::Scope {
    WRITER.with(|slot| {
        if let Ok(mut slot) = slot.try_borrow_mut() {
            slot.writer();
        }
    });
    axile_accounting::decision::observe(leg, ledger_decision)
}

fn ledger_decision(
    leg: u64,
    layout: &'static axile_trace::Layout,
    values: &[axile_trace::Value<'_>],
) {
    // A callback already has a row. Keep its precise Pending or Leg binding.
    if !axile_trace::full() {
        axile_trace::dynamic(build(), layout.id(), values);
        return;
    }
    WRITER.with(|slot| {
        let Ok(mut slot) = slot.try_borrow_mut() else {
            return;
        };
        let Some(writer) = slot.active.as_mut() else {
            slot.lost_record();
            return;
        };
        operation::write(writer, leg, || {
            axile_trace::dynamic(build(), layout.id(), values)
        });
    })
}
