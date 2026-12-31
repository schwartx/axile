//! 每次柜台请求扣额一次。下单和撤单还须在实际发送前消费许可。
use super::{counters::Counters, dispatch::current_command, session::Session};
use crate::runtime::{execution::executor::Executor, Account, Error, Result};
use axile_accounting::{
    control::Progress,
    engine::{Action, Command},
};
use std::sync::Arc;
use tokio::sync::Notify;

pub struct Charge {
    session: Session,
    index: usize,
    finished: std::sync::atomic::AtomicBool,
}

// 在发起请求的线程捕获来源和执行命令。柜台可在自己的线程上调用 meter。
pub struct Meter<'a> {
    session: &'a Session,
    command: Option<(Arc<Executor>, Arc<Command>)>,
    source: String,
}

impl<'a> Meter<'a> {
    pub fn new(session: &'a Session) -> Self {
        Self {
            session,
            command: current_command(&session.identity.instance_id),
            source: session.operation_source(),
        }
    }

    fn reserve(
        &self,
        op: &str,
        symbol: Option<&str>,
        order: Option<&str>,
        ticket: Option<u64>,
    ) -> Result<usize> {
        if !axile_storage::operations().any(|name| name == op) {
            return Err(Error::invalid(format!("未知账户指令: {op}")));
        }
        let session = self.session;
        let id = &session.identity.instance_id;
        let validate = || match &self.command {
            Some((engine, cmd)) => {
                let permit = engine.authorize_request(cmd, id, op, symbol, ticket, order);
                // 驱动器可能已先进入停止态。保留控制器确认的终止原因，让在途命令
                // 走正常收尾。清理权限和没有终止证据的拒绝仍按原授权结果处理。
                if permit.is_err() && !matches!(cmd.action, Action::Cleanup(_)) {
                    session.checkpoint()?;
                }
                Ok(permit?)
            }
            None if ticket.is_some() => Err(Error::invalid("缺少预留额度凭据")),
            None => Ok((None, false, None)),
        };
        let (deadline, cleanup, reserved) = validate()?;
        let _trace = crate::runtime::trace::observe(
            self.command
                .as_ref()
                .map_or(0, |(engine, cmd)| engine.trace_leg(cmd.leg)),
        );
        if let Some(key) = reserved {
            session.checkpoint()?;
            let mut state = session.risk.lock().unwrap();
            let ms = session.clock.ms();
            let result = state.flow.claim_operation(
                id,
                key,
                op,
                symbol,
                &self.source,
                order,
                ms,
                session.clock.monotonic(),
            );
            state.signal_next(ms);
            return Ok(result?);
        }
        let mut ms = session.clock.ms();
        let key = session
            .risk
            .lock()
            .unwrap()
            .flow
            .enqueue_operation(id, op, symbol, ms, deadline)?;
        let queue_changed = || {
            if let Some(account) = &session.account {
                account.stream.queue_changed();
            }
        };
        let mut waiter = None;
        let result = (|| loop {
            if !cleanup {
                session.checkpoint()?;
            }
            ms = session.clock.ms();
            let now = session.clock.monotonic();
            let mut state = session.risk.lock().unwrap();
            match state
                .flow
                .progress_operation(id, key, &self.source, order, ms, now)?
            {
                Progress::Timeout => {
                    return Err(Error::new(
                        tonic::Code::DeadlineExceeded,
                        "等待账户流控额度超时",
                    ))
                }
                Progress::Complete(index) => return Ok(index),
                // 保护任务按业务时钟轮询。释放本次队列位置和账户操作锁，下一轮重新裁决。
                Progress::Wait(_) if self.source == "conditional" => {
                    return Err(Error::busy("条件单等待账户流控额度"));
                }
                Progress::Wait(delay) => {
                    // 在注册等待者的锁内再查一次，避免恰好错过规则变更的唤醒。
                    session.check_policy()?;
                    let entering = waiter.is_none();
                    let event = waiter.get_or_insert_with(|| {
                        let event = Arc::new(Notify::new());
                        state.waiters.insert(key.1, event.clone());
                        event
                    });
                    state.signal_next(ms);
                    drop(state);
                    if entering {
                        queue_changed();
                    }
                    session.runtime.block_on(Counters::wait(
                        event,
                        &session.clock,
                        delay.map(|d| now + d),
                    ));
                }
            }
        })();
        let mut state = session.risk.lock().unwrap();
        let next = state.flow.quota.release(key, ms);
        state.waiters.remove(&key.1);
        state.signal(next);
        drop(state);
        if waiter.is_some() {
            queue_changed();
        }
        result
    }

    pub fn acquire(
        &self,
        op: &str,
        symbol: Option<&str>,
        order: Option<&str>,
        ticket: Option<u64>,
    ) -> Result<Charge> {
        let session = self.session;
        let identity = &session.identity;
        let index = self.reserve(op, symbol, order, ticket)?;
        let charge = Charge {
            session: session.clone(),
            index,
            finished: false.into(),
        };
        let risk = session.risk.lock().unwrap();
        if let Some((message, time)) = risk.blocked(identity, index)? {
            let mut error = Error::blocked("COMMON.ACCOUNT_CONTROL.BLOCKED", message);
            error.quota_block = Some(Box::new(crate::runtime::error::QuotaBlock {
                failure: (
                    format!("quota:{}:{index}", identity.instance_id),
                    op.into(),
                    "blocked".into(),
                    symbol.unwrap_or_default().into(),
                    order.map(str::to_owned),
                    error.message.clone(),
                    time,
                ),
                nested: false,
            }));
            return Err(error);
        }
        if let Some(account) = &session.account {
            account
                .stream
                .publish(risk.control_mirror(identity, index)?);
        }
        Ok(charge)
    }
}

impl Charge {
    pub(in crate::runtime) fn session(&self) -> &Session {
        &self.session
    }

    pub fn confirm(&self) -> Result<()> {
        let s = &self.session;
        s.check_policy()?;
        s.risk.lock().unwrap().confirm(
            &s.identity.instance_id,
            self.index,
            s.clock.ms(),
            s.clock.monotonic(),
        )
    }

    pub fn finish(self, error: Option<&Error>, order_id: Option<String>) -> Result<()> {
        let limit = error
            .and_then(|e| e.details["limited_until"].as_i64())
            .map(|t| ("*", t));
        self.record(error.is_some(), order_id, limit)
    }

    pub fn record(
        &self,
        failed: bool,
        order_id: Option<String>,
        limit: Option<(&str, i64)>,
    ) -> Result<()> {
        let s = &self.session;
        let mut state = s.risk.lock().unwrap();
        state.finish(
            &s.identity.instance_id,
            self.index,
            s.clock.ms(),
            failed,
            order_id,
            limit,
        )?;
        self.finished
            .store(true, std::sync::atomic::Ordering::Relaxed);
        Ok(())
    }
}

// 接口在确认前异常退出也必须交还间隔许可。
impl Drop for Charge {
    fn drop(&mut self) {
        if self.finished.load(std::sync::atomic::Ordering::Relaxed) {
            return;
        }
        let s = &self.session;
        let id = &s.identity.instance_id;
        if let Ok(mut state) = s.risk.lock() {
            if state
                .flow
                .controls
                .get(id)
                .and_then(|c| c.events.get(&self.index))
                .is_some_and(|row| row.2 == "pending")
            {
                let _ = state.finish(id, self.index, s.clock.ms(), true, None, None);
            }
        }
    }
}

pub fn with_session<T>(
    account: &Account,
    catalog: bool,
    f: impl FnOnce(&Session) -> Result<T>,
) -> Result<T> {
    if !catalog {
        if let Some(s) = account.risk.primary() {
            return f(&s);
        }
    }
    let session = account.risk.lease(account, catalog)?;
    let result = f(&session);
    account.risk.release_lease(account, session, catalog)?;
    result
}
