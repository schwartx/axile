//! Callback budgets exclude trusted host work. Never commit a stale epoch.
use super::*;

impl Slot {
    // 插件已返回后，宿主排队等额度、报单、核对回执的时间不计入插件回调预算。
    // 期间断线、失效、停机、过期和队列上限仍然生效。仅供本模块受信任的适配器调用。
    pub fn host_call<T>(&self, call: impl FnOnce() -> T) -> Result<T> {
        let remaining = {
            let mut s = self.state.lock().unwrap();
            let end = s
                .callback_until
                .take()
                .ok_or_else(|| Error::invalid("缺少活动回调"))?;
            let remaining = end.saturating_sub(self.clock.time_us());
            if !s.live() || remaining <= 0 {
                return Err(Error::unavailable("常驻回调已失效"));
            }
            remaining
        };
        let result = call();
        let mut s = self.state.lock().unwrap();
        if s.live() {
            s.callback_until = Some(self.clock.time_us().saturating_add(remaining));
            self.wake.notify_one();
        }
        Ok(result)
    }

    pub(super) fn deliver(
        self: &Arc<Self>,
        mut s: std::sync::MutexGuard<'_, State>,
        mut input: Delivery,
        plugin: &mut impl Handler,
    ) -> Result<()> {
        let mut epoch = input.epoch;
        let previous = s.checkpoint.processed;
        let start = self.clock.time_us();
        let mut expires_us = None;
        match &mut input.event {
            Event::Timer { key, expired, .. } => {
                // A callback can send before it returns. From this point a
                // checkpoint reader may only restore a non-trading expiry
                // notice for this key, never another live order opportunity.
                let Some(timer) = Arc::make_mut(&mut s.checkpoint).timers.get_mut(key) else {
                    s.mailbox.queued_timers.remove(key);
                    return Ok(());
                };
                expires_us = timer.expires_us.replace(timer.due_us);
                *expired |= expires_us.is_some_and(|end| start >= end);
                if *expired {
                    epoch = 0;
                }
            }
            Event::Reconciled { .. }
            | Event::Session { open: false, .. }
            | Event::Stale(_)
            | Event::Connection(_)
            | Event::Position(None)
            | Event::Paused => epoch = 0,
            _ => (),
        }
        s.callback_until = Some(start.saturating_add(CALLBACK_TIMEOUT_US));
        let disarmed = matches!(input.event, Event::Timer { .. }).then(|| s.checkpoint.clone());
        drop(s);
        let persistent = self.api.leg().is_none();
        if persistent {
            self.wake.notify_one();
        }
        if let Some(c) = disarmed {
            self.host_call(|| plugin.persist(&c, self.api.owner().instance.get()))??;
        }
        let mut context = Context {
            slot: self.clone(),
            permit: input.receipt.take().unwrap_or_else(|| Permit {
                slot: Arc::downgrade(self),
                sequence: input.sequence,
                target: None,
                due_us: match &input.event {
                    Event::Timer { due_us, .. } => Some(*due_us),
                    _ => None,
                },
                expires_us,
                epoch,
            }),
            timers: BTreeMap::new(),
            checkpoint: None,
        };
        plugin.on_event(&input, &mut context)?;
        let mut s = self.state.lock().unwrap();
        let end = s.callback_until.take().unwrap_or(start);
        if !s.live() {
            return Ok(());
        }
        if self.clock.time_us() >= end {
            return Err(Error::unavailable("插件回调超时"));
        }
        // 单轮任务的进度和停止由 Driver 负责，不写常驻检查点，也不唤醒常驻计时器。
        if !persistent {
            return Ok(());
        }
        let committed = input.epoch == s.epoch;
        let durable = s.commit(&input, context, committed)?;
        // 串行回调已结束，此时旧授权只能存在于队列、回执或未触发的计时器中。
        if s.prune && (s.mailbox.depth() == 0 || input.sequence % CAPACITY as u64 == 0) {
            let (seq, mut due) = s.mailbox.oldest_signal();
            for t in s.checkpoint.timers.values() {
                due = due.min(t.due_us);
            }
            s.contracts
                .retain(|_, c| c.subscribed || seq <= c.through || due <= c.cutoff);
            s.prune = s.contracts.values().any(|c| !c.subscribed);
        }
        drop(s);
        if let Some(c) = durable {
            plugin.persist(&c, self.api.owner().instance.get())?;
        }
        self.wake.notify_one();
        self.record(&input, previous, committed);
        Ok(())
    }
}
