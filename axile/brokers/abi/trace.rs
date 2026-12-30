//! One optional trace hook for native brokers. It never enters the broker's
//! trading ABI. All arguments are borrowed for one synchronous call.
use super::{
    AxHost, AxStr, AxTraceCapture, AxTraceContext, AxTraceLayout, AxTraceOpen, AxTraceScope,
    AxTraceTask, AxTraceValue, AxTraceWrite,
};
use axile_trace_site::{Layout, Value, MAX_FIELDS};
use std::sync::OnceLock;
use std::{cell::Cell, future::Future};

struct Link {
    hi: u64,
    lo: u64,
    write: AxTraceWrite,
    scope: AxTraceScope,
    capture: AxTraceCapture,
    open_task: AxTraceOpen,
}
static LINK: OnceLock<Link> = OnceLock::new();

#[doc(hidden)]
pub fn link(
    hi: u64,
    lo: u64,
    write: AxTraceWrite,
    scope: AxTraceScope,
    capture: AxTraceCapture,
    open_task: AxTraceOpen,
) {
    let _ = LINK.set(Link {
        hi,
        lo,
        write,
        scope,
        capture,
        open_task,
    });
}

thread_local! {
    static BACKGROUND: Cell<AxTraceTask> = const { Cell::new(AxTraceTask { context: 0, complete: None }) };
    static REQUEST: Cell<Option<AxTraceContext>> = const { Cell::new(None) };
}

/// Copy just the host's process-local identity while submitting a request.
pub fn capture() -> AxTraceContext {
    LINK.get()
        .and_then(|link| link.capture)
        .map(|take| unsafe { take() })
        .unwrap_or_default()
}

/// Attribute synchronous follow-up work on another thread to that request.
pub fn resume<T>(owner: AxTraceContext, body: impl FnOnce() -> T) -> T {
    struct Restore(Option<AxTraceContext>);
    impl Drop for Restore {
        fn drop(&mut self) {
            REQUEST.set(self.0);
        }
    }
    let _guard = Restore(REQUEST.replace(Some(owner)));
    body()
}

/// Restore the host context for each poll, even after a thread switch.
/// A cancelled task has no completion marker. No operation is kept alive.
///
/// # Safety
/// The host must be the live AxHost supplied to this broker's create call.
pub unsafe fn background<F: Future>(host: &AxHost, work: F) -> impl Future<Output = F::Output> {
    let mut task = LINK
        .get()
        .and_then(|link| link.open_task)
        .map(|open| open(host.ctx))
        .unwrap_or_default();
    async move {
        if task.complete.is_none() {
            return work.await;
        }
        struct Restore(AxTraceTask);
        impl Drop for Restore {
            fn drop(&mut self) {
                BACKGROUND.set(self.0);
            }
        }
        let mut work = std::pin::pin!(work);
        let result = std::future::poll_fn(|cx| {
            let _guard = Restore(BACKGROUND.replace(task));
            let ready = work.as_mut().poll(cx);
            task = BACKGROUND.get();
            ready
        })
        .await;
        if let Some(complete) = task.complete {
            complete(task.context);
        }
        result
    }
}

/// The synchronous host scope may create a Pending or directly bound row.
/// Never let a missing hook or a repeated invocation alter the business call.
pub fn report<T>(body: impl FnOnce() -> T) -> T {
    use std::{
        ffi::c_void,
        panic::{catch_unwind, AssertUnwindSafe},
    };
    let Some(scope) = LINK.get().and_then(|link| link.scope) else {
        return body();
    };
    // The host calls once and does not retain the borrowed closure. Catch
    // panics here so that no unwind crosses the host boundary.
    unsafe extern "C" fn invoke(data: *mut c_void) {
        let f = &mut *data.cast::<&mut dyn FnMut()>();
        f();
    }
    let mut run = Some(body);
    let mut result = None;
    let mut invoke_once = || {
        if let Some(f) = run.take() {
            result = Some(catch_unwind(AssertUnwindSafe(f)))
        }
    };
    let mut callback: &mut dyn FnMut() = &mut invoke_once;
    unsafe { scope(Some(invoke), std::ptr::from_mut(&mut callback).cast()) }
    match result {
        Some(Ok(value)) => value,
        Some(Err(e)) => std::panic::resume_unwind(e),
        // A disabled or incompatible trace hook must never swallow the push.
        None => run.expect("callback did not run")(),
    }
}

pub fn emit(layout: &'static Layout, values: &[Value<'_>]) {
    let Some(link) = LINK.get() else { return };
    let Some(write) = link.write else { return };
    let mut tags = [0; MAX_FIELDS];
    let mut cells = [AxTraceValue::default(); MAX_FIELDS];
    for ((cell, tag), v) in cells.iter_mut().zip(&mut tags).zip(values) {
        *tag = v.tag();
        match *v {
            Value::Null => (),
            Value::Bool(n) => cell.bits = n.into(),
            Value::Uint(n) => cell.bits = n,
            Value::Sint(n) => cell.bits = n as u64,
            Value::F32(n) => cell.bits = n.to_bits().into(),
            Value::F64(n) => cell.bits = n.to_bits(),
            Value::Str(s) => cell.data = AxStr::borrow(s),
            Value::Bytes(bytes) => {
                cell.data = AxStr {
                    data: bytes.as_ptr(),
                    len: bytes.len(),
                }
            }
        }
    }
    let task = BACKGROUND.get();
    let request = REQUEST.get();
    let desc = AxTraceLayout {
        site: layout.id(),
        owner: request.unwrap_or(AxTraceContext {
            context: task.context,
            leg: 0,
        }),
        types: AxStr {
            data: tags.as_ptr(),
            len: values.len(),
        },
    };
    if !unsafe { write(link.hi, link.lo, &desc, cells.as_ptr()) }
        && request.is_none()
        && task.context != 0
    {
        BACKGROUND.set(AxTraceTask {
            complete: None,
            ..task
        });
    }
}

#[macro_export]
macro_rules! install_trace {
    () => {
        #[no_mangle]
        extern "C" fn axile_broker_trace_build_v1() -> $crate::AxStr {
            $crate::AxStr::borrow(env!("AXILE_TRACE_BUILD"))
        }

        #[no_mangle]
        extern "C" fn axile_broker_trace_link_v1(
            hi: u64,
            lo: u64,
            write: $crate::AxTraceWrite,
            scope: $crate::AxTraceScope,
            capture: $crate::AxTraceCapture,
            open_task: $crate::AxTraceOpen,
        ) {
            $crate::trace::link(hi, lo, write, scope, capture, open_task)
        }
    };
}
