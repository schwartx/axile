//! Execution schema: only allow-listed projections, never messages, accounts or raw payloads.
use super::*;
use axile_trace::{value, Writer};
use std::{
    cell::RefCell,
    fs, io,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

macro_rules! fields {
    ($($name:ident=$id:literal),*) => {
        $(const $name:u32=$id;)*
        const FIELDS:&str=concat!($(stringify!($id),"\tengine\tboundary\t",stringify!($name),"\n"),*);
    }
}
fields!(
    RUN = 5,
    NOW = 6,
    WALL = 7,
    LEG = 8,
    TICKET = 9,
    SYMBOL = 10,
    ACTION = 11,
    DOC = 12,
    ORDER = 13,
    CODE = 14,
    RESULT = 15,
    BUY = 16,
    PRICE = 17,
    QUANTITY = 18,
    MARKET = 19,
    HANDLE = 20,
    INTENT = 21,
    STATUS = 22,
    FILLED = 23,
    FINISHED = 24,
    CANCEL = 25,
    OFFSET = 26,
    REDUCE_ONLY = 27,
    PARALLEL = 28,
    DEADLINE = 29,
    VALUABLE = 30,
    STRATEGY = 31,
    BLOCKED = 32,
    TS = 33
);

fn open() -> io::Result<Writer> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let root = PathBuf::from(std::env::var_os("AXILE_TRACE_DIR").ok_or(io::ErrorKind::NotFound)?);
    if !root.is_absolute() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        if fs::symlink_metadata(&root)?.permissions().mode() & 0o077 != 0 {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        builder.mode(0o700);
    }
    let dir = root.join(format!(
        "{}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    builder.create(&dir)?;
    // Collectors discover map.tsv. The ring must already be readable when it appears.
    let writer = Writer::create(dir.join("events.ring"), 1 << 20)?;
    fs::write(
        dir.join("map.tsv"),
        [
            FIELDS,
            MAP_1,
            orders::MAP_2,
            orders::MAP_3,
            progress::MAP_4,
            flow::MAP_5,
        ]
        .concat(),
    )?;
    Ok(writer)
}

pub(super) fn record<T>(run: impl FnOnce() -> T) -> T {
    thread_local! {static WRITER:RefCell<Option<Writer>>=RefCell::new(open().ok());}
    WRITER.with(|slot| {
        let mut writer = slot.try_borrow_mut().ok();
        match writer.as_deref_mut().and_then(Option::as_mut) {
            Some(w) => w.record(|| {
                if let Ok(now) = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
                {
                    value(TS, &now.as_micros())
                }
                run()
            }),
            None => run(),
        }
    })
}

pub(super) trait Capture {
    fn capture(&self, key: &str);
}
impl Capture for &str {
    fn capture(&self, _: &str) {
        value(RUN, self)
    }
}
impl Capture for bool {
    fn capture(&self, key: &str) {
        value(
            match key {
                "cancel" => CANCEL,
                "valuable" => VALUABLE,
                _ => RESULT,
            },
            self,
        )
    }
}
impl Capture for usize {
    fn capture(&self, _: &str) {
        value(PARALLEL, self)
    }
}
impl Capture for i64 {
    fn capture(&self, _: &str) {
        value(WALL, self)
    }
}
impl Capture for u64 {
    fn capture(&self, key: &str) {
        value(if key == "leg" { LEG } else { TICKET }, self)
    }
}
impl Capture for f64 {
    fn capture(&self, key: &str) {
        value(if key == "deadline" { DEADLINE } else { NOW }, self)
    }
}
impl<T: Capture> Capture for Option<T> {
    fn capture(&self, key: &str) {
        if let Some(v) = self {
            v.capture(key)
        }
    }
}
impl Capture for String {
    fn capture(&self, _: &str) {}
}
impl Capture for () {
    fn capture(&self, _: &str) {}
}
impl Capture for Projection {
    fn capture(&self, _: &str) {}
}
impl Capture for crate::resident::Error {
    fn capture(&self, _: &str) {}
}
impl Capture for Failure {
    fn capture(&self, _: &str) {
        value(CODE, &self.code);
        value(BLOCKED, &self.blocked)
    }
}
impl Capture for Intent {
    fn capture(&self, _: &str) {
        value(STRATEGY, self.trace_variant().0)
    }
}
impl Capture for Reply {
    fn capture(&self, _: &str) {
        self.failure.capture("failure");
        if let Some(id) = &self.id {
            value(ORDER, id)
        }
    }
}
impl<T: Capture, E: Capture> Capture for Result<T, E> {
    fn capture(&self, key: &str) {
        match self {
            Ok(v) => {
                value(RESULT, "Ok");
                v.capture(key)
            }
            Err(e) => {
                value(RESULT, "Err");
                e.capture(key)
            }
        }
    }
}
impl Capture for Batch {
    fn capture(&self, key: &str) {
        value(FINISHED, &self.finished);
        for c in &self.commands {
            if axile_trace::full() {
                break;
            }
            c.capture(key)
        }
    }
}
impl Capture for &Command {
    fn capture(&self, _: &str) {
        value(TICKET, &self.ticket);
        value(LEG, &self.leg);
        value(SYMBOL, &self.symbol);
        let (kind, doc) = self.action.trace_variant();
        value(ACTION, kind);
        value(DOC, doc);
        match &self.action {
            Action::Submit(s) => {
                value(BUY, &s.buy);
                value(PRICE, &s.price);
                value(QUANTITY, &s.quantity);
                value(MARKET, &s.market);
                value(HANDLE, &s.handle);
                value(INTENT, &s.intent);
                value(OFFSET, s.offset);
                value(REDUCE_ONLY, &s.reduce_only)
            }
            Action::Cancel(k, _) | Action::Reconcile(k) | Action::Trades(k) => {
                value(SYMBOL, &k.0);
                value(ORDER, &k.1)
            }
            Action::SaveOrders(_, _, rows) => {
                for (_, r) in rows {
                    if axile_trace::full() {
                        break;
                    }
                    value(ORDER, &r.1);
                    value(STATUS, &r.6);
                    value(FILLED, &r.7)
                }
            }
            Action::SaveTerminal(_, row) => {
                value(SYMBOL, &row.0 .0);
                value(ORDER, &row.0 .1);
                value(STATUS, &row.1 .4)
            }
            _ => {}
        }
    }
}
