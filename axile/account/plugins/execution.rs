//! Driver 和账户时钟只提供输入。实例串行推进到下一个等待点，空闲时不占用线程。
use super::*;
use crate::runtime::execution::{
    driver::{ExecutionLeg, Run},
    native::algorithm::Execution,
};
use axile_accounting::engine::{Action, Command, Notice};
use std::collections::HashMap;

impl task::Managed for ExecutionLeg {
    fn inspect(leg: &Leg) -> Option<(bool, Option<i64>)> {
        let inbox = leg.inbox.lock().unwrap();
        let granted = inbox.turn.is_some();
        (granted || inbox.plugin.is_some()).then_some((granted, None))
    }

    fn advance(leg: &Arc<Leg>) -> Result<Yield> {
        let run = &leg.run;
        let _trace = crate::runtime::trace::observe(run.engine.trace_leg(leg.id()));
        if leg.inbox.lock().unwrap().plugin.is_none() {
            let algorithm = run.algorithms.start(leg)?;
            leg.inbox.lock().unwrap().plugin = Some(Box::new(algorithm));
        }
        Leg::drive(
            &leg.inbox,
            &mut leg.as_ref(),
            Some((&leg.clock, leg.deadline())),
            |memory| run.algorithms.save(leg.symbol(), memory.clone()),
        )
    }

    fn returned(leg: &Leg, result: Result<Yield>) {
        let done = leg.inbox.lock().unwrap().turn.take().unwrap();
        let _ = done.send(result);
    }
}

impl Leg {
    pub fn drive(
        inbox: &Mutex<Inbox<ExecutionLeg>>,
        host: &mut impl Execution,
        deadline: Option<(&Clock, i64)>,
        save: impl FnOnce(&Value),
    ) -> Result<Yield> {
        let mut plugin = inbox.lock().unwrap().plugin.take();
        if plugin.is_none() {
            return Err(Error::internal("执行腿已被取走"));
        }
        let mut budget = 4096;
        let result = Self::drain(inbox, &mut plugin, |algorithm, s, (mut event, payload)| {
            event.more = (!s.queue.is_empty()).into();
            drop(s);
            algorithm.deliver(host, inbox, (event, payload), &mut budget, deadline)
        });
        if let Some(mut algorithm) = plugin {
            algorithm.stop(host);
            save(&algorithm.memory);
        } else {
            save(&inbox.lock().unwrap().plugin.as_ref().unwrap().memory);
        }
        result
    }
}

impl Account {
    pub(in crate::runtime) async fn deliver_batch(
        &self,
        run: &Arc<Run>,
        legs: &mut HashMap<u64, Arc<Leg>>,
        notices: &[Notice],
        commands: Vec<Command>,
        mut broker: impl FnMut(Command),
    ) -> Result<()> {
        // 只访问有输入的实例。首条被接纳的回执决定顺序，主动唤醒排在回执之后。
        let mut ready = Vec::new();
        for n in notices {
            let Some(leg) = legs.get(&n.instance.get()) else {
                continue;
            };
            let mut inbox = leg.inbox.lock().unwrap();
            if inbox.accept(n) {
                inbox.decisions.remove(&n.ticket);
                if inbox.queue.len() == 1 {
                    ready.push(leg.clone());
                }
            }
        }
        let signals = std::mem::take(&mut *run.signalled.lock().unwrap());
        for id in signals {
            let Some(leg) = legs.get(&id) else { continue };
            let mut inbox = leg.inbox.lock().unwrap();
            if inbox.queue.is_empty() {
                ready.push(leg.clone());
            }
            inbox.signal();
        }
        for leg in ready {
            self.advance_leg(legs, leg).await?;
        }
        for cmd in commands {
            if matches!(cmd.action, Action::Launch) {
                let leg = self.plugins.launch(run.clone(), cmd.leg)?;
                self.advance_leg(legs, leg).await?;
            } else {
                broker(cmd);
            }
        }
        Ok(())
    }

    // 票据在收件箱中，交接只允许该实例推进到下一次等待。
    async fn advance_leg(&self, legs: &mut HashMap<u64, Arc<Leg>>, leg: Arc<Leg>) -> Result<()> {
        let id = leg.api.owner().instance.get();
        let (done, result) = oneshot::channel();
        leg.inbox.lock().unwrap().turn = Some(done);
        if let std::collections::hash_map::Entry::Vacant(entry) = legs.entry(id) {
            entry.insert(leg.clone());
            leg.start(self);
        } else {
            leg.wake.notify_one();
        }
        let run = &leg.run;
        if let Yield::Finished(issue) = result
            .await
            .map_err(|_| Error::internal("插件执行中断"))??
        {
            legs.remove(&id);
            self.plugins.registry().tasks.remove(leg.symbol());
            run.engine
                .driver()
                .strategy_finished(&run.key, leg.id(), issue)?;
        }
        run.control.wake.notify_one();
        Ok(())
    }
}

impl Runtime {
    fn launch(&self, run: Arc<Run>, id: u64) -> Result<Arc<Leg>> {
        run.trace_owner(id);
        let api = run.engine.driver().trading_api(&run.key, id)?;
        let leg = Arc::new(Task {
            api,
            clock: run.control.clock.clone(),
            wake: Arc::default(),
            host: ExecutionLeg { run },
            inbox: Mutex::new(Inbox::new(Default::default(), None)),
        });
        {
            let mut registry = self.registry();
            if registry.tasks.contains_key(leg.symbol()) {
                return Err(Error::busy("合约已有运行任务"));
            }
            registry.tasks.insert(leg.symbol().into(), leg.clone());
        }
        Ok(leg)
    }

    pub(in crate::runtime) fn release(&self, owner: u64) {
        // 撤销挂起票据需要回调交易引擎，先释放登记锁。
        let retired: Vec<_> = self
            .registry()
            .tasks
            .extract_if(.., |_, l| l.run.engine.owner == owner)
            .collect();
        for (_, leg) in retired {
            let plugin = leg.inbox.lock().unwrap().plugin.take();
            leg.wake.notify_one();
            if let Some(mut algorithm) = plugin {
                algorithm.stop(&mut leg.as_ref());
            }
        }
    }

    pub(in crate::runtime) fn leg(&self, symbol: &str) -> Option<Arc<Leg>> {
        self.registry().tasks.get(symbol).cloned()
    }

    pub(in crate::runtime) fn volume_lost(&self, trades: bool) {
        let legs: Vec<_> = self.registry().tasks.values().cloned().collect();
        for leg in legs {
            leg.inbox.lock().unwrap().volume.interrupt(trades);
        }
    }
}
