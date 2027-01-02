//! 一个任务只有一个消费者。取出最后一条输入后，检查空队列和交还插件共用一次加锁。
use super::*;
use crate::runtime::trace::Operation;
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

// 一个 Tokio 任务独占一次推进。常驻实例在回调中仍须监控撤权和超时。
pub trait Managed: Host + Sized {
    fn inspect(task: &Task<Self>) -> Option<(bool, Option<i64>)>;
    fn advance(task: &Arc<Task<Self>>) -> Result<Yield>;
    fn returned(task: &Task<Self>, result: Result<Yield>);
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

impl<H: Managed> Task<H>
where
    Self: Send + Sync + 'static,
{
    pub(super) fn start(self: &Arc<Self>, account: &Account) {
        let task = self.clone();
        let active = account.plugins.active.subscribe();
        account.runtime.spawn(Operation::inherit(async move {
            task.serve().await;
            drop(active);
        }));
    }

    async fn serve(self: Arc<Self>) {
        let mut work = tokio::task::JoinSet::new();
        while let Some((ready, deadline)) = H::inspect(&self) {
            if ready && work.is_empty() {
                let task = self.clone();
                work.spawn_blocking(Operation::capture(move || H::advance(&task)));
            }
            tokio::select! {
                _ = self.wake.notified() => (),
                _ = self.clock.wait_until(deadline.unwrap_or_default()), if deadline.is_some() => (),
                Some(done) = work.join_next(), if !work.is_empty() => {
                    H::returned(&self, done.map_err(Error::from).and_then(|out| out));
                }
            }
        }
        work.join_next().await;
        // 归属和健康检查可以暂留任务引用。实例应在账户交接结束前释放。
        let plugin = self.inbox.lock().unwrap().plugin.take();
        drop(plugin);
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
