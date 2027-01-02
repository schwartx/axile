//! 每份待交付的输入只入队一次。空队列收到首个输入时通知消费者。
use super::{Error, Result, Yield};
use std::collections::VecDeque;

pub(in crate::runtime) struct Inbox<T> {
    pub(in crate::runtime) queue: VecDeque<T>,
    pub(super) sequence: u64,
    pub(super) peak: usize,
}

impl<T> Default for Inbox<T> {
    fn default() -> Self {
        Self {
            queue: VecDeque::new(),
            sequence: 0,
            peak: 0,
        }
    }
}

impl<T> Inbox<T> {
    pub(in crate::runtime) fn first(input: T) -> Self {
        let mut inbox = Self::default();
        inbox.push(input);
        inbox
    }

    pub(in crate::runtime) fn push(&mut self, input: T) -> bool {
        self.queue.push_back(input);
        self.sequence = self.sequence.saturating_add(1);
        self.peak = self.peak.max(self.queue.len());
        self.queue.len() == 1
    }

    pub(in crate::runtime) fn pop(&mut self) -> Option<T> {
        self.queue.pop_front()
    }
}

// 一次只消费一个输入。同步产生的新输入继续交付，直到挂起、结束或失败。
pub(in crate::runtime) fn run_ready<P, I>(
    plugin: &mut P,
    mut pop: impl FnMut(&mut P) -> Option<I>,
    mut deliver: impl FnMut(&mut P, I) -> Result<Option<Yield>>,
) -> Result<Yield> {
    use std::panic::{catch_unwind, AssertUnwindSafe};
    catch_unwind(AssertUnwindSafe(|| {
        while let Some(input) = pop(plugin) {
            if let Some(outcome) = deliver(plugin, input)? {
                return Ok(outcome);
            }
        }
        Ok(Yield::Pending)
    }))
    .unwrap_or_else(|_| Err(Error::internal("插件异常退出")))
}
