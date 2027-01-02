//! 一个任务只有一个消费者。取出最后一条输入后，检查空队列和交还插件共用一次加锁。
use super::*;
use std::sync::MutexGuard;

pub enum Yield {
    Pending,
    Finished(Option<axile_accounting::engine::Failure>),
}

pub trait Host {
    type Plugin;
    type Input;
    type State;
}

pub struct Task<H: Host> {
    pub api: TradingApi,
    pub(super) clock: Arc<Clock>,
    pub(in crate::runtime) wake: Arc<Notify>,
    pub(in crate::runtime) host: H,
    pub(in crate::runtime) inbox: Mutex<Inbox<H>>,
}

impl<H: Host> std::ops::Deref for Task<H> {
    type Target = H;
    fn deref(&self) -> &H {
        &self.host
    }
}

impl<H: Host> Task<H> {
    pub(super) fn deadline(&self) -> i64 {
        self.clock.time_us().saturating_add(CALLBACK_TIMEOUT_US)
    }

    // 回放也从同一个入口消费，只有账户任务需要时钟与交易权限。
    pub(in crate::runtime) fn drain(
        inbox: &Mutex<Inbox<H>>,
        plugin: &mut Option<Box<H::Plugin>>,
        mut deliver: impl FnMut(
            &mut H::Plugin,
            MutexGuard<'_, Inbox<H>>,
            H::Input,
        ) -> Result<Option<Yield>>,
    ) -> Result<Yield> {
        use std::panic::{catch_unwind, AssertUnwindSafe};
        catch_unwind(AssertUnwindSafe(|| loop {
            let mut s = inbox.lock().unwrap();
            let Some(input) = s.queue.pop_front() else {
                s.plugin = plugin.take();
                return Ok(Yield::Pending);
            };
            if let Some(outcome) = deliver(plugin.as_deref_mut().unwrap(), s, input)? {
                return Ok(outcome);
            }
        }))
        .unwrap_or_else(|_| Err(Error::internal("插件异常退出")))
    }
}
