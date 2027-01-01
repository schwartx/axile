//! Driver 和账户时钟只提供输入。实例串行推进到下一个等待点，空闲时不占用线程。
use super::*;
use crate::runtime::execution::{
    driver::{ExecutionLeg, Run},
    feed::Feed,
    native::task::Task,
};
use axile_accounting::engine::{Command, Notice};
use std::collections::HashMap;

impl Leg {
    fn poll(&self, inputs: Option<&Vec<(usize, &Notice)>>) -> Option<usize> {
        let mut plugin = self.plugin.lock().unwrap();
        let task = plugin.as_mut()?;
        let mut rank = usize::MAX;
        for &(index, notice) in inputs.into_iter().flatten() {
            if task.accept(notice) {
                self.feed.lock().unwrap().forget(notice.ticket);
                rank = rank.min(index);
            }
        }
        task.ready().then_some(rank)
    }
}

impl Runtime {
    pub(in crate::runtime) fn launch(&self, run: Arc<Run>, command: Arc<Command>) -> Result<()> {
        let api = run.engine.driver().trading_api(&run.key, command.leg)?;
        let feed = Arc::new(Mutex::new(Feed::new(&run, api.clone())));
        let leg = Arc::new(Instance {
            api,
            clock: run.control.clock.clone(),
            wake: run.control.wake.clone(),
            host: ExecutionLeg { run, command, feed },
            plugin: Mutex::new(None),
        });
        {
            let mut registry = self.registry();
            if registry.tasks.contains_key(leg.symbol()) {
                return Err(Error::busy("合约已有运行任务"));
            }
            registry.tasks.insert(leg.symbol().into(), leg.clone());
        }
        let task = leg.run.algorithms.start(&leg).inspect_err(|_| {
            self.registry().tasks.remove(leg.symbol());
        })?;
        self.execute(&leg, Box::new(task))
    }

    fn execute(&self, leg: &Leg, task: Box<Task>) -> Result<()> {
        let _trace = crate::runtime::trace::observe(leg.run.engine.trace_leg(leg.command.leg));
        let outcome = leg.resume(task, |task| {
            let result = task.drive(&mut &*leg, Some((&leg.clock, leg.deadline())));
            leg.run.algorithms.save(leg.symbol(), task.memory.clone());
            result
        });
        if matches!(outcome, Ok(Yield::Pending)) {
            leg.wake.notify_one();
        } else {
            self.registry().tasks.remove(leg.symbol());
            if let Yield::Finished(issue) = outcome? {
                leg.finish(issue);
            }
        }
        Ok(())
    }

    pub(in crate::runtime) fn advance(
        &self,
        owner: Option<u64>,
        notices: Vec<Notice>,
    ) -> Result<Option<i64>> {
        let Some(id) = owner else {
            let mut next = None;
            let ready: Vec<_> = self
                .slots()
                .into_iter()
                .filter_map(|s| s.poll(&mut next).map(|p| (s, p)))
                .collect();
            for (slot, plugin) in ready {
                tokio::task::spawn_blocking(move || slot.dispatch(plugin));
            }
            return Ok(next);
        };
        let mut inputs = HashMap::<_, Vec<_>>::new();
        for (index, n) in notices.iter().enumerate() {
            inputs.entry(n.instance).or_default().push((index, n));
        }
        let instances: Vec<_> = self
            .registry()
            .tasks
            .values()
            .filter(|l| l.run.engine.owner == id)
            .cloned()
            .collect();
        // 先收齐本批输入，再按首条有效回执的次序推进。
        let mut ready: Vec<_> = instances
            .into_iter()
            .filter_map(|l| {
                l.poll(inputs.get(&l.api.owner().instance))
                    .map(|rank| (rank, l))
            })
            .collect();
        ready.sort_by_key(|(rank, _)| *rank);
        for (_, leg) in ready {
            if let Some(task) = leg.take() {
                self.execute(&leg, task)?;
            }
        }
        Ok(None)
    }

    pub(in crate::runtime) fn release(&self, owner: u64) {
        // 撤销挂起票据需要回调交易引擎，先释放登记锁。
        let retired: Vec<_> = self
            .registry()
            .tasks
            .extract_if(.., |_, l| l.run.engine.owner == owner)
            .collect();
        for (_, leg) in retired {
            if let Some(mut task) = leg.take() {
                task.stop(&mut leg.as_ref());
            }
        }
    }

    pub(in crate::runtime) fn feed(&self, symbol: &str) -> Option<SharedFeed> {
        self.registry().feed(symbol)
    }

    pub(in crate::runtime) fn volume_lost(&self, trades: bool) {
        let feeds = self
            .registry()
            .tasks
            .values()
            .map(|l| l.feed.clone())
            .collect::<Vec<_>>();
        for feed in feeds {
            feed.lock().unwrap().volume_lost(trades);
        }
    }
}
