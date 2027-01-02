//! 插件挂起时由实例持有，运行时只归当前消费者。插件调用期间不持锁。
use super::*;

pub enum Yield {
    Pending,
    Finished(Option<axile_accounting::engine::Failure>),
}
pub struct Task<H, P> {
    pub api: TradingApi,
    pub(super) clock: Arc<Clock>,
    pub(super) wake: Arc<Notify>,
    pub(in crate::runtime) host: H,
    pub(super) plugin: Mutex<Option<Box<P>>>,
}

impl<H, P> std::ops::Deref for Task<H, P> {
    type Target = H;
    fn deref(&self) -> &H {
        &self.host
    }
}

impl<H, P> Task<H, P> {
    pub(super) fn take(&self) -> Option<Box<P>> {
        self.plugin.lock().unwrap().take()
    }

    // 队列由空转为非空时，只有已挂起的插件需要唤醒；正在消费的实例交还时会复查输入。
    pub(in crate::runtime) fn signal(&self) {
        if self.plugin.lock().unwrap().is_some() {
            self.wake.notify_one();
        }
    }

    // 只有等待下一次输入的插件才重新登记。结束和失败的结果交给各自的业务所有者。
    pub(super) fn resume(
        &self,
        mut plugin: Box<P>,
        run: impl FnOnce(&mut P) -> Result<Yield>,
    ) -> Result<Yield> {
        let result = run(&mut plugin);
        if matches!(result, Ok(Yield::Pending)) {
            *self.plugin.lock().unwrap() = Some(plugin);
        }
        result
    }

    pub(super) fn deadline(&self) -> i64 {
        self.clock.time_us().saturating_add(CALLBACK_TIMEOUT_US)
    }
}
