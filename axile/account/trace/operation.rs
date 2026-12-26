//! A task owns an identity, never a writer or a pending Ring row. Explicitly
//! capture the identity at spawn_blocking, process and foreign thread boundaries.
use super::WRITER;
use axile_trace::{Context, Writer};
use std::sync::{
    atomic::{AtomicBool, Ordering::Relaxed},
    Arc, OnceLock,
};

tokio::task_local! {static CURRENT: Operation;}

#[derive(Clone)]
pub struct Operation(Arc<Owner>);

struct Owner {
    context: Context,
    account: OnceLock<i64>,
    run: String,
    kind: &'static str,
    published: AtomicBool,
    missing: AtomicBool,
}

impl Operation {
    /// Only on internal replies, and only when the child actually missed data.
    pub const GAP_HEADER: &'static str = "x-axile-trace-gap";
    const GAP_FIELD: &'static str = "trace_missing";
    /// Reserved for issued validation jobs before an account exists.
    pub const PRE_ACCOUNT: i64 = -1;
    pub fn validation(account: Option<i64>, run: String) -> Self {
        Self::new(account.unwrap_or(Self::PRE_ACCOUNT), run, "validation")
    }

    pub fn new(account: i64, run: String, kind: &'static str) -> Self {
        Self::scoped(account.into(), run, kind)
    }

    pub fn pending(kind: &'static str) -> Self {
        Self::scoped(OnceLock::new(), crate::runtime::id(), kind)
    }

    fn scoped(account: OnceLock<i64>, run: String, kind: &'static str) -> Self {
        Self(Arc::new(Owner {
            context: Context::fresh(),
            account,
            run,
            kind,
            published: AtomicBool::new(false),
            missing: AtomicBool::new(false),
        }))
    }
    pub fn start(account: i64, kind: &'static str) -> Self {
        Self::new(account, crate::runtime::id(), kind)
    }
    pub(super) fn context(&self) -> Context {
        self.0.context
    }
    pub fn id(&self) -> &str {
        &self.0.run
    }
    pub fn account(&self) -> i64 {
        *self.0.account.get_or_init(|| 0)
    }
    pub fn incomplete(&self) -> bool {
        self.0.missing.load(Relaxed)
    }
    pub fn mark_incomplete(&self) {
        self.0.missing.store(true, Relaxed);
    }
    pub(crate) fn child_reply(mut reply: serde_json::Value) -> serde_json::Value {
        if CURRENT.try_with(Self::incomplete).unwrap_or(false) {
            if let Some(fields) = reply.as_object_mut() {
                fields.insert(Self::GAP_FIELD.into(), true.into());
            }
        }
        reply
    }
    pub fn receive_reply(mut reply: serde_json::Value) -> serde_json::Value {
        if reply
            .as_object_mut()
            .and_then(|v| v.remove(Self::GAP_FIELD))
            == Some(true.into())
        {
            Self::child_lost();
        }
        reply
    }
    pub fn child_lost() {
        if let Some(op) = Self::current() {
            if !op.0.missing.swap(true, Relaxed) {
                // @trace 子进程记录不完整，部分步骤可能缺失
                trace!();
            }
        }
    }
    /// A nested request may lose even its owner record. Its parent can still
    /// mark the gap without retaining a writer or waiting for collection.
    pub(crate) fn request<T>(&self, f: impl FnOnce() -> T) -> T {
        let child = Self::new(self.account(), self.id().to_owned(), self.kind());
        let result = child.run(f);
        if child.incomplete() {
            self.mark_incomplete();
        }
        result
    }
    /// An optional plugin link must never participate in admission or retries.
    pub(crate) fn check_broker(linked: bool) {
        if linked {
            return;
        }
        if let Some(op) = Self::current() {
            if op.0.missing.swap(true, Relaxed) {
                return;
            }
        } else if axile_accounting::decision::current() == 0 {
            return;
        }
        // @trace 交易接口未提供内部记录，只能核对本机观察到的结果
        trace!();
    }
    pub fn assigned(&self) -> bool {
        self.0.account.get().is_some()
    }
    /// Called after the business layer validates a binding. The first write
    /// freezes it too. A later lookup must never redirect earlier rows.
    pub fn select(account: i64) -> bool {
        Self::current().is_some_and(|op| op.0.account.set(account).is_ok())
    }
    pub fn kind(&self) -> &'static str {
        self.0.kind
    }
    /// Only known RPC method names may reach the diagnostic writer. Do not
    /// sample heartbeats, subscription traffic, views or diagnostics.
    pub fn method(name: &str) -> Option<&'static str> {
        Some(match name {
            "Connect" => "connect",
            "Disconnect" => "disconnect",
            "Execute" => "admission",
            "Terminate" => "termination",
            "Sync" | "GetAssets" => "assets",
            "CalculatePortfolio" | "PlanRebalance" => "portfolio",
            "GetIncomeStatement" | "RepairHistory" | "SaveCorrections" | "StageCorrections" => {
                "history"
            }
            "GetSettlementInfo" => "settlement",
            "QueryPlugin"
            | "GetSignalParameters"
            | "GetSignalRates"
            | "GetRepairTrades"
            | "GetMarginRates"
            | "GetCommissionRates"
            | "GetValuationQuotes"
            | "GetInstruments" => "market",
            "UpdateConfig" => "config",
            "CancelOrder" => "cancel",
            _ => return None,
        })
    }

    pub fn inherit<F: std::future::Future>(
        future: F,
    ) -> impl std::future::Future<Output = F::Output> {
        let selected = Self::current();
        async move {
            match selected {
                Some(op) => op.scope(future).await,
                None => future.await,
            }
        }
    }

    pub fn current() -> Option<Self> {
        CURRENT.try_with(Clone::clone).ok()
    }

    pub fn run<T>(&self, f: impl FnOnce() -> T) -> T {
        CURRENT.sync_scope(self.clone(), f)
    }
    pub async fn scope<T>(&self, future: impl std::future::Future<Output = T>) -> T {
        CURRENT.scope(self.clone(), future).await
    }
    pub fn capture<T>(f: impl FnOnce() -> T) -> impl FnOnce() -> T {
        let selected = Self::current();
        move || match selected {
            Some(op) => op.run(f),
            None => f(),
        }
    }
}

impl Owner {
    fn write(&self, writer: &mut Writer, emit: impl FnOnce()) {
        if !self.published.load(Relaxed) {
            // A racing first use may repeat exactly the same owner. The index
            // is idempotent and rejects any conflicting assignment.
            writer.record_with(self.context, || {
                axile_trace::operation(*self.account.get_or_init(|| 0), &self.run, self.kind);
            });
            self.published.store(true, Relaxed);
        }
        writer.record_with(self.context, emit);
    }
}

impl Drop for Owner {
    fn drop(&mut self) {
        if !self.published.load(Relaxed) {
            return;
        }
        // Trailer missing on abrupt process exit or writer exhaustion.
        let _ = WRITER.try_with(|slot| {
            let Ok(mut slot) = slot.try_borrow_mut() else {
                return;
            };
            slot.emit(|writer| {
                writer.record_with(self.context, || {
                    axile_trace::complete(self.missing.load(Relaxed) || std::thread::panicking());
                });
            });
        });
    }
}

pub fn lost() {
    let _ = CURRENT.try_with(Operation::mark_incomplete);
}

/// Preserve the authoritative leg of orders/fills. A synchronous push is
/// recorded independently even when re-entering an operation on its thread.
pub(super) fn write(writer: &mut Writer, leg: u64, f: impl FnOnce()) {
    if leg != 0 {
        writer.record_unbound(|| {
            axile_trace::bind_leg(leg);
            f()
        });
    } else if let Some(op) = Operation::current() {
        op.0.write(writer, f)
    } else {
        writer.record_unbound(f);
    }
}
