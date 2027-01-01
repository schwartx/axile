//! 主会话、人工操作与后台查询共用账户计数器。
use super::counters::{Counters, Identity, Shared};
use crate::runtime::{clock::Clock, id, pb, quota::QuotaStream, Account, Control, Error, Result};
use crate::runtime::{ledger::Ledger, resident::Permit};
use axile_storage::account::{parse_override, resolve, EffectiveAccountControlPolicy};
use axile_storage::quota::Snapshot;
use std::{
    cell::RefCell,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
};
pub type Session = Arc<Guard>;

// 额度会话可以共享，常驻授权只属于发起本次操作的回调。柜台嵌套查询沿用同一来源。
#[derive(Clone)]
pub(in crate::runtime) enum Scope {
    Account(String),
    Resident(Permit),
    Conditional,
}

impl Scope {
    pub(super) fn name(&self) -> &str {
        match self {
            Self::Account(name) => name,
            Self::Resident(_) => "resident",
            Self::Conditional => "conditional",
        }
    }

    pub(in crate::runtime) fn background(&self) -> bool {
        matches!(self, Self::Resident(_) | Self::Conditional)
    }
}

impl From<&str> for Scope {
    fn from(name: &str) -> Self {
        Self::Account(name.to_owned())
    }
}

thread_local! {
    static SCOPED: RefCell<Option<(Session, Scope)>> = const { RefCell::new(None) };
}
pub struct Guard {
    pub identity: Identity,
    pub clock: Arc<Clock>,
    pub runtime: tokio::runtime::Handle,
    pub(crate) risk: Shared,
    pub account: Option<AccountSession>,
    retired: AtomicBool,
}
pub struct AccountSession {
    pub policy: EffectiveAccountControlPolicy,
    pub(crate) stream: QuotaStream,
    pub book: Ledger,
    pub control: Option<Arc<Control>>,
}
impl Identity {
    fn new(
        account_id: Option<u128>,
        broker_type: String,
        execution_id: Option<String>,
        operation: Option<&str>,
        clock: &Clock,
    ) -> Self {
        Self {
            account_id,
            broker_type,
            execution_id,
            instance_id: id(),
            started_at_ms: clock.ms(),
            source: operation.unwrap_or("algorithm").into(),
            context_kind: if operation.is_some() {
                "account_operation"
            } else {
                "execution"
            }
            .into(),
        }
    }
}
impl Guard {
    pub fn standalone(
        account_id: Option<u128>,
        broker_type: String,
        execution_id: Option<String>,
        rules: axile_accounting::control::Policy,
        clock: Arc<Clock>,
        runtime: tokio::runtime::Handle,
    ) -> Result<Session> {
        let identity = Identity::new(account_id, broker_type, execution_id, None, &clock);
        let risk = Shared::default();
        Counters::open_control(&risk, &identity, rules, None, None)?;
        Ok(Arc::new(Self {
            identity,
            clock,
            runtime,
            risk,
            account: None,
            retired: AtomicBool::new(false),
        }))
    }
    pub(super) fn check_policy(&self) -> Result<()> {
        if self.retired.load(Ordering::Acquire) {
            return Err(Error::unavailable("账户控制规则已更新，原额度会话已失效"));
        }
        Ok(())
    }
    pub fn checkpoint(&self) -> Result<()> {
        self.check_policy()?;
        if let Some(account) = &self.account {
            if let Some(control) = &account.control {
                account
                    .book
                    .read(|book| control.checkpoint(book.interruption()))?;
            }
        }
        Ok(())
    }
    pub(in crate::runtime) fn with_scope<T>(
        self: &Arc<Self>,
        scope: Scope,
        f: impl FnOnce() -> T,
    ) -> T {
        let previous = SCOPED.replace(Some((self.clone(), scope)));
        let result = f();
        SCOPED.set(previous);
        result
    }
    pub fn operation_source(&self) -> String {
        self.scope().name().to_owned()
    }
    pub(in crate::runtime) fn scope(&self) -> Scope {
        SCOPED.with_borrow(|scope| {
            scope
                .as_ref()
                .filter(|(g, _)| g.identity.instance_id == self.identity.instance_id)
                .map_or_else(
                    || Scope::Account(self.identity.source.clone()),
                    |(_, source)| source.clone(),
                )
        })
    }
}
#[derive(Default)]
struct State {
    primary: Option<Session>,
    last: Option<Snapshot>,
    background: Option<Session>,
    due: f64,
    users: usize,
}

#[derive(Default)]
pub struct Risk {
    pub(crate) native: Shared,
    state: Mutex<State>,
    opening: Mutex<()>,
}

impl Risk {
    pub fn interrupt(&self) {
        let mut native = self.native.lock().unwrap();
        native.flow.interrupt();
        native.wake();
        native.wake_executors();
    }
    fn create(
        &self,
        account: &Account,
        run: &str,
        operation: Option<&str>,
        control: Option<&Arc<Control>>,
    ) -> Result<Session> {
        let config = account.config.lock().unwrap();
        let overrides = parse_override(config["account_control_override"].clone())
            .map_err(|e| Error::invalid(e.to_string()))?;
        let policy = resolve(
            config["account_control_preset"]
                .as_str()
                .unwrap_or_default()
                .into(),
            overrides.as_ref(),
        )
        .map_err(|e| Error::invalid(e.to_string()))?;
        drop(config);
        let active = self
            .state
            .lock()
            .unwrap()
            .primary
            .as_ref()
            .map(|g| g.identity.instance_id.clone());
        let identity = Identity::new(
            Some(account.account_id as u128),
            account.plugin.id().to_owned(),
            Some(run.into()),
            operation,
            &account.clock,
        );
        Counters::open_control(
            &self.native,
            &identity,
            policy.engine_policy(),
            Some(account.path.clone()),
            active,
        )?;
        let guard = Arc::new(Guard {
            identity,
            clock: account.clock.clone(),
            runtime: account.runtime.clone(),
            risk: self.native.clone(),
            retired: AtomicBool::new(false),
            account: Some(AccountSession {
                policy,
                stream: account.quota.clone(),
                book: account.ledger.clone(),
                control: control.cloned(),
            }),
        });
        let message = self.native.lock().unwrap().open_message(&guard.identity)?;
        account.quota.publish(message);
        Ok(guard)
    }

    pub fn open(
        &self,
        account: &Account,
        run: &str,
        operation: Option<&str>,
        control: Option<&Arc<Control>>,
    ) -> Result<()> {
        let _init = self.opening.lock().unwrap();
        if self.state.lock().unwrap().primary.is_some() {
            return Err(Error::busy("上一额度会话尚未提交"));
        }
        let guard = self.create(account, run, operation, control)?;
        let mut state = self.state.lock().unwrap();
        state.primary = Some(guard);
        state.last = None;
        Ok(())
    }

    pub fn executing(&self, key: &str) -> bool {
        self.state
            .lock()
            .unwrap()
            .primary
            .as_ref()
            .is_some_and(|g| g.identity.execution_id.as_deref() == Some(key))
    }

    pub fn primary(&self) -> Option<Session> {
        SCOPED
            .with_borrow(|scope| scope.as_ref().map(|(guard, _)| guard.clone()))
            .or_else(|| self.state.lock().unwrap().primary.clone())
    }
    fn flush(&self, account: &Account, guard: &Session, close: bool) -> Result<()> {
        let warning = Counters::flush_control(
            &self.native,
            &account.path,
            &guard.identity,
            account.clock.ms(),
            &account.clock.now(),
            close,
        )?;
        if warning.is_some() {
            // @trace 额度已保存，预警等待重试
            trace!();
        } else if close {
            account.quota.publish(axile_storage::QuotaMessage::Commit(
                guard.identity.instance_id.clone(),
            ));
        }
        Ok(())
    }

    fn frame(&self, guard: &Session, display: bool, committed: Option<bool>) -> Result<Snapshot> {
        self.native.lock().unwrap().control_snapshot(
            &guard.account.as_ref().unwrap().policy,
            &guard.identity,
            guard.clock.ms(),
            display,
            committed,
        )
    }
    pub(crate) fn sample(&self, account: &Account, display: bool) -> Result<pb::Quota> {
        let (primary, last) = {
            let state = self.state.lock().unwrap();
            (state.primary.clone(), state.last.clone())
        };
        let mut sample = pb::Quota {
            sampled_at_ms: account.clock.ms(),
            snapshot: last,
            ..Default::default()
        };
        if let Some(guard) = primary {
            let frame = self.frame(&guard, display, None)?;
            // 资产核对和连接准备也会占用主会话，但它们不是调仓执行。
            if guard.identity.context_kind == "account_operation" {
                sample.account_waiting.clone_from(&frame.waiting);
                sample.account_waiting_total = frame.waiting_total;
            }
            sample.snapshot = Some(frame);
        } else if display {
            // 手动撤单和查委托可能只开独立会话，不能把它们写进上次执行的快照。
            (sample.account_waiting, sample.account_waiting_total) = self
                .native
                .lock()
                .unwrap()
                .waiting_for(Some(account.account_id as u128), sample.sampled_at_ms)?;
        }
        Ok(sample)
    }

    fn release(&self, account: &Account, guard: Session, primary: bool) -> Result<()> {
        let result = self.flush(account, &guard, true);
        if primary {
            let final_frame = self.frame(&guard, true, Some(result.is_ok())).ok();
            let mut state = self.state.lock().unwrap();
            state.primary = None;
            state.last = final_frame;
        }
        self.native
            .lock()
            .unwrap()
            .close_control(&guard.identity.instance_id);
        result
    }
    pub fn finish(&self, account: &Account) -> Result<()> {
        let guard = self.state.lock().unwrap().primary.clone();
        if let Some(guard) = guard {
            self.release(account, guard, true)?;
        }
        Ok(())
    }

    pub(in crate::runtime) fn scoped<T>(
        &self,
        account: &Account,
        scope: impl Into<Scope>,
        call: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        let scope = scope.into();
        let background = scope.background();
        // 常驻交易与保护共用账户计数器，生命周期独立于调仓的停止和截止时间。
        let (guard, borrowed) = if background {
            (self.lease(account, false)?, false)
        } else {
            let existing = self.state.lock().unwrap().primary.clone();
            match existing {
                Some(guard) => (guard, true),
                None => {
                    let _init = self.opening.lock().unwrap();
                    let run = format!("orders-{}", id());
                    (self.create(account, &run, Some(scope.name()), None)?, false)
                }
            }
        };
        let result = guard.with_scope(scope, call);
        if background {
            self.release_lease(account, guard, false)?;
        } else if borrowed {
            self.flush(account, &guard, false)?;
        } else {
            self.release(account, guard, false)?;
        }
        result
    }

    pub fn lease(&self, account: &Account, catalog: bool) -> Result<Session> {
        let _init = self.opening.lock().unwrap();
        let guard = if catalog {
            self.create(
                account,
                &format!("catalog-{}", id()),
                Some("instrument_catalog"),
                None,
            )?
        } else {
            let current = self.state.lock().unwrap().background.clone();
            let guard = match current {
                Some(g) => {
                    g.check_policy()?;
                    g
                }
                None => self.create(account, &id(), Some("resident"), None)?,
            };
            let mut state = self.state.lock().unwrap();
            if state.background.is_none() {
                state.background = Some(guard.clone());
                state.due = account.clock.monotonic() + 30.;
            }
            state.users += 1;
            guard
        };
        Ok(guard)
    }
    pub fn release_lease(&self, account: &Account, guard: Session, catalog: bool) -> Result<()> {
        if catalog {
            return self.release(account, guard, false);
        }
        let mut state = self.state.lock().unwrap();
        state.users -= 1;
        if state.users == 0 {
            drop(state);
            if guard.retired.load(Ordering::Acquire) {
                self.maintain(account)?;
            }
            account.wake();
        }
        Ok(())
    }

    // 新请求不能借用旧规则。唤醒仍在等额度的请求，已扣额的操作在最后一份租约归还后一起结算。
    pub(in crate::runtime) fn policy_changed(&self, account: &Account) -> Result<()> {
        {
            let _init = self.opening.lock().unwrap();
            let mut state = self.state.lock().unwrap();
            let Some(guard) = &state.background else {
                return Ok(());
            };
            guard.retired.store(true, Ordering::Release);
            state.due = account.clock.monotonic();
        }
        self.native.lock().unwrap().wake();
        self.maintain(account).map(drop)
    }

    pub fn maintain(&self, account: &Account) -> Result<Option<f64>> {
        let _init = self.opening.lock().unwrap();
        let guard = {
            let mut state = self.state.lock().unwrap();
            if state.background.is_none() || state.users != 0 {
                return Ok(None);
            }
            if state.due > account.clock.monotonic() {
                return Ok(Some(state.due));
            }
            state.background.take().unwrap()
        };
        self.release(account, guard, false)?;
        Ok(None)
    }

    pub fn close(&self, account: &Account) -> Result<()> {
        self.interrupt();
        let result = self.finish(account);
        let guard = self.state.lock().unwrap().background.take();
        if let Some(guard) = guard {
            self.release(account, guard, false)?;
        }
        result
    }
}
