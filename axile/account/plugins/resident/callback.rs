//! Callback budgets exclude trusted host work. Never commit a stale epoch.
use super::*;

impl Task<Callback, plugin::Adapter> {
    // 只监控插件实际执行的时间。检查点、等待额度和柜台调用由各自的超时与撤权约束。
    pub fn invoke<T>(&self, call: impl FnOnce((&Clock, i64)) -> Result<T>) -> Result<T> {
        let mut s = self.state.lock().unwrap();
        if !s.live() {
            return Err(Error::unavailable("常驻回调已失效"));
        }
        let end = self.deadline();
        s.callback_until = Some(end);
        self.wake_by(&mut s, end);
        drop(s);
        let result = call((&self.clock, end));
        self.state.lock().unwrap().callback_until = None;
        result
    }

    pub(super) fn drive(self: &Arc<Self>, plugin: &mut plugin::Adapter) -> Result<Yield> {
        run_ready(
            plugin,
            |_| {
                // 取出计时器和取消其交易权限必须在同一次加锁内完成。
                let mut s = self.state.lock().unwrap();
                let input = s.inbox.pop()?;
                Some((s, input))
            },
            |plugin, (mut s, mut input)| {
                let mut epoch = input.epoch;
                let previous = s.checkpoint.processed;
                let start = self.clock.time_us();
                let mut expires_us = None;
                match &mut input.event {
                    Event::Timer { key, expired, .. } => {
                        // A callback can send before it returns. From this point a
                        // checkpoint reader may only restore a non-trading expiry
                        // notice for this key, never another live order opportunity.
                        let Some(timer) = Arc::make_mut(&mut s.checkpoint).timers.get_mut(key)
                        else {
                            s.queued_timers.remove(key);
                            return Ok(None);
                        };
                        expires_us = timer.expires_us.replace(timer.due_us);
                        *expired |= expires_us.is_some_and(|end| start >= end);
                        if *expired {
                            epoch = 0;
                        }
                    }
                    Event::Reconciled { .. }
                    | Event::Stale(_)
                    | Event::Connection(_)
                    | Event::Position(None)
                    | Event::Paused => epoch = 0,
                    _ => (),
                }
                let disarmed =
                    matches!(input.event, Event::Timer { .. }).then(|| s.checkpoint.clone());
                drop(s);
                if let Some(c) = disarmed {
                    plugin.persist(&c, self.api.owner().instance.get())?;
                }
                let mut context = Context {
                    task: self.clone(),
                    permit: match &input.event {
                        Event::Receipt { permit, .. } => permit.clone(),
                        _ => Permit {
                            task: Arc::downgrade(self),
                            sequence: input.sequence,
                            signal_us: match &input.event {
                                Event::Quote(q) => {
                                    input.time_us.min(q.timestamp.saturating_mul(1000))
                                }
                                _ => input.time_us,
                            },
                            target: None,
                            due_us: match &input.event {
                                Event::Timer { due_us, .. } => Some(*due_us),
                                _ => None,
                            },
                            expires_us,
                            epoch,
                        },
                    },
                    timers: BTreeMap::new(),
                    checkpoint: None,
                };
                plugin.on_event(&input, &mut context)?;
                let mut s = self.state.lock().unwrap();
                if !s.live() {
                    return Ok(None);
                }
                let committed = input.epoch == s.epoch;
                let due = context.timers.values().flatten().map(|t| t.due_us).min();
                let durable = s.commit(&input, context, committed)?;
                if !committed && matches!(input.event, Event::Timer { .. }) {
                    self.wake_by(&mut s, start);
                } else if let Some(at) = due {
                    self.wake_by(&mut s, at);
                }
                // 串行回调已结束，此时旧授权只能存在于队列、回执或未触发的计时器中。
                if s.prune && (s.inbox.queue.is_empty() || input.sequence % CAPACITY as u64 == 0) {
                    let (seq, mut due) = s.inbox.oldest_signal();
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
                self.record(&input, previous, committed);
                Ok(None)
            },
        )
    }
}
