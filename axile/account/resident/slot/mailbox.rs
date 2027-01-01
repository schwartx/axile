//! Only the instance worker consumes this bounded FIFO. Queue changes and
//! permission transitions share the instance lock, never held over plugin code.
use super::*;

pub(super) struct Pending {
    pub(super) input: Delivery,
    pub(super) epoch: u64,
    pub(super) receipt: Option<Permit>,
}

#[derive(Default)]
pub(super) struct Mailbox {
    pub(super) sequence: u64,
    pub(super) peak: usize,
    pub(super) coalesced: u64,
    queue: VecDeque<Pending>,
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
    pub(super) fn clear(&mut self) {
        self.queue.clear();
        self.queued_timers.clear();
    }
    pub(super) fn discard_timers(&mut self, cancel: impl Fn(&str) -> bool) {
        self.queue.retain(|p| {
            if let Event::Timer { key, .. } = &p.input.event {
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
        // Only adjacent snapshots may collapse. Never reorder across a fill or timer.
        if self.spec.quotes == Quotes::Latest
            && matches!(event, Event::Quote(_))
            && mailbox
                .queue
                .back()
                .is_some_and(|p| matches!((&p.input.event,&event),(Event::Quote(a),Event::Quote(b)) if a.row.0==b.row.0))
        {
            mailbox.queue.pop_back();
            mailbox.coalesced += 1;
        }
        if mailbox.queue.len() >= self.spec.capacity || mailbox.sequence == u64::MAX {
            self.retire(s, Some("事件积压超限，需核对账本并从检查点重建".into()));
            return;
        }
        mailbox.sequence += 1;
        mailbox.queue.push_back(Pending {
            epoch: receipt
                .as_ref()
                .filter(|p| p.epoch != 0)
                .map_or(s.epoch, |p| p.epoch),
            receipt,
            input: Delivery {
                sequence: mailbox.sequence,
                time_us: now,
                event,
            },
        });
        mailbox.peak = mailbox.peak.max(mailbox.queue.len());
        self.ready.notify_one();
    }

    pub(super) fn consume(self: &Arc<Self>, plugin: &mut impl Plugin) -> Result<()> {
        loop {
            let mut s = self.state.lock().unwrap();
            while s.mailbox.queue.is_empty() && s.live() {
                s = self.ready.wait(s).unwrap();
            }
            if !s.live() {
                return Ok(());
            }
            let pending = s.mailbox.queue.pop_front().unwrap();
            self.deliver(s, pending, plugin)?;
        }
    }
}
