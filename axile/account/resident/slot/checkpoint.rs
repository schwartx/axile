//! A callback commits its sequence, timer mutations and payload together.
//! Disarm before invocation so a crash cannot replay a live trading signal.
use super::*;

impl State {
    pub(super) fn commit(
        &mut self,
        input: &Delivery,
        context: Context,
        committed: bool,
    ) -> Result<Option<Arc<Checkpoint>>> {
        let fired = if let Event::Timer { key, .. } = &input.event {
            self.mailbox.queued_timers.remove(key);
            Some(key)
        } else {
            None
        };
        if !committed {
            return Ok(None);
        }
        let changed = fired.is_some()
            || context.checkpoint.is_some()
            || !context.timers.is_empty()
            || matches!(
                input.event,
                Event::Reconciled { .. } | Event::Paused | Event::Resumed
            );
        let saved = Arc::make_mut(&mut self.checkpoint);
        if !context.timers.is_empty() {
            let retained = saved
                .timers
                .keys()
                .filter(|k| Some(*k) != fired && !context.timers.contains_key(*k))
                .count();
            if retained + context.timers.values().filter(|t| t.is_some()).count()
                > context.slot.spec.capacity
            {
                return Err(Error::invalid("计时器数量超过上限"));
            }
            self.mailbox
                .discard_timers(|key| context.timers.contains_key(key));
        }
        if let Some(key) = fired {
            saved.timers.remove(key);
        }
        for (key, value) in context.timers {
            if let Some(timer) = value {
                saved.timers.insert(key, timer);
            } else {
                saved.timers.remove(&key);
            }
        }
        saved.processed = input.sequence;
        if let Event::Reconciled { day, .. } = &input.event {
            saved.day.clone_from(day);
        }
        if let Some(value) = context.checkpoint {
            saved.payload = value;
        }
        Ok(changed.then(|| self.checkpoint.clone()))
    }
}

impl Slot {
    pub(super) fn next_timers(
        &self,
        s: &mut State,
        now: i64,
        mut next: Option<i64>,
    ) -> Option<i64> {
        let mut due = Vec::new();
        for (key, timer) in &s.checkpoint.timers {
            if s.mailbox.queued_timers.contains(key) {
                continue;
            }
            if timer.due_us <= now {
                due.push((
                    timer.due_us,
                    key.clone(),
                    timer.expires_us.is_some_and(|d| now >= d),
                ));
            } else {
                next = Some(next.map_or(timer.due_us, |n| n.min(timer.due_us)));
            }
        }
        due.sort();
        for (due_us, key, expired) in due {
            s.mailbox.queued_timers.insert(key.clone());
            self.enqueue(
                s,
                Event::Timer {
                    key,
                    due_us,
                    expired,
                },
                now,
            );
        }
        next
    }
}
