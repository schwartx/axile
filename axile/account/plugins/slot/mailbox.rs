//! Only the instance worker consumes this bounded FIFO. Queue changes and
//! permission transitions share the instance lock, never held over plugin code.
use super::*;

#[derive(Default)]
pub(super) struct Mailbox {
    pub(super) sequence: u64,
    pub(super) peak: usize,
    queue: VecDeque<Delivery>,
    // Includes the in-flight callback until its checkpoint is committed.
    pub(super) queued_timers: std::collections::BTreeSet<String>,
}

impl Mailbox {
    pub(super) fn new(sequence: u64) -> Self {
        Self {
            sequence,
            ..Default::default()
        }
    }
    pub(super) fn depth(&self) -> usize {
        self.queue.len()
    }
    // 回执可以跨多次回调继承原始信号。清理撤权记录时不能只看队头。
    pub(super) fn oldest_signal(&self) -> (u64, i64) {
        self.queue
            .iter()
            .fold((u64::MAX, i64::MAX), |(seq, due), p| match &p.receipt {
                Some(r) => (seq.min(r.sequence), due.min(r.due_us.unwrap_or(i64::MAX))),
                None => (seq.min(p.sequence), due),
            })
    }
    pub(super) fn clear(&mut self) {
        self.queue.clear();
        self.queued_timers.clear();
    }
    pub(super) fn discard_timers(&mut self, cancel: impl Fn(&str) -> bool) {
        self.queue.retain(|p| {
            if let Event::Timer { key, .. } = &p.event {
                if cancel(key) {
                    self.queued_timers.remove(key);
                    return false;
                }
            }
            true
        });
    }
}

impl Slot {
    pub(super) fn enqueue(&self, s: &mut State, event: Event, now: i64) {
        self.queue(s, event, now, None);
    }

    // 回执保留原请求的期限和权限。等待额度或回报期间发生接管，仍交付结果，但不能借此重新下单。
    pub fn receipt(&self, request_id: u64, result: Value, permit: Permit) {
        let mut s = self.state.lock().unwrap();
        self.queue(
            &mut s,
            Event::Receipt { request_id, result },
            self.clock.time_us(),
            Some(permit),
        );
    }

    fn queue(&self, s: &mut State, event: Event, now: i64, receipt: Option<Permit>) {
        if !s.live() {
            return;
        }
        let mailbox = &mut s.mailbox;
        if mailbox.queue.len() >= CAPACITY || mailbox.sequence == u64::MAX {
            self.retire(s, Some("事件积压超限，需核对账本并从检查点重建".into()));
            return;
        }
        mailbox.sequence += 1;
        mailbox.queue.push_back(Delivery {
            epoch: receipt
                .as_ref()
                .filter(|p| p.epoch != 0)
                .map_or(s.epoch, |p| p.epoch),
            receipt,
            sequence: mailbox.sequence,
            time_us: now,
            event,
        });
        mailbox.peak = mailbox.peak.max(mailbox.queue.len());
        self.ready.notify_one();
    }

    pub fn advance(
        self: &Arc<Self>,
        notices: Vec<Notice>,
        plugin: &mut impl Handler,
    ) -> Result<()> {
        self.enqueue(
            &mut self.state.lock().unwrap(),
            Event::Advance(notices),
            self.clock.time_us(),
        );
        self.drain(plugin)
    }

    // 同一个串行消费入口。执行任务由账户工作线程推进，独立实例等待下一次推送。
    pub fn drain(self: &Arc<Self>, plugin: &mut impl Handler) -> Result<()> {
        let wait = self.api.leg().is_none();
        loop {
            let mut s = self.state.lock().unwrap();
            while s.mailbox.queue.is_empty() && s.live() {
                if !wait {
                    return Ok(());
                }
                s = self.ready.wait(s).unwrap();
            }
            if !s.live() {
                return if wait {
                    Ok(())
                } else {
                    Err(Error::unavailable(
                        s.fault.clone().unwrap_or_else(|| "插件已停止".into()),
                    ))
                };
            }
            let pending = s.mailbox.queue.pop_front().unwrap();
            self.deliver(s, pending, plugin)?;
        }
    }
}
