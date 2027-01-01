//! Driver 和账户时钟只提供输入。实例串行推进到下一个等待点，空闲时不占用线程。
use super::*;
use crate::runtime::execution::{
    driver::{ExecutionLeg, Run},
    feed::Feed,
};
use axile_accounting::engine::{Command, Notice};
use std::collections::HashMap;

// 先收齐本批输入，再按首条有效回执的次序推进。无回执时维持登记顺序。
fn ready_batch<T>(
    instances: Vec<Arc<T>>,
    mut poll: impl FnMut(&T) -> Option<usize>,
) -> impl Iterator<Item = Arc<T>> {
    let mut ready: Vec<_> = instances
        .into_iter()
        .filter_map(|i| poll(&i).map(|rank| (rank, i)))
        .collect();
    ready.sort_by_key(|(rank, _)| *rank);
    ready.into_iter().map(|(_, i)| i)
}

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
        self.state
            .lock()
            .unwrap()
            .claim(task.ready())
            .then_some(rank)
    }

    fn close(&self) {
        self.state.lock().unwrap().retire(None);
        let plugin = self.plugin.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(mut task) = plugin {
            task.stop(&mut &*self);
        }
        self.feed.lock().unwrap().close();
    }
}

impl Drop for Registry {
    fn drop(&mut self) {
        for leg in self.tasks.values() {
            leg.close();
        }
    }
}

impl Registry {
    fn remove_task(&mut self, leg: &Arc<Leg>) {
        if self
            .tasks
            .get(leg.symbol())
            .is_some_and(|l| Arc::ptr_eq(l, leg))
        {
            self.tasks.remove(leg.symbol());
        }
    }
}

impl Runtime {
    pub(in crate::runtime) fn launch(&self, run: Arc<Run>, command: Arc<Command>) -> Result<()> {
        let api = run.engine.driver().trading_api(&run.key, command.leg)?;
        let feed = Arc::new(Mutex::new(Feed::new(&run, api.clone())));
        let leg = Leg::new(
            api,
            &run.control.clock,
            &run.control.wake,
            ExecutionLeg {
                run: run.clone(),
                command,
                feed,
            },
            None,
            (),
            Phase::Running,
        );
        {
            let mut registry = self.registry();
            if registry.tasks.contains_key(leg.symbol()) {
                return Err(Error::busy("合约已有运行任务"));
            }
            leg.state.lock().unwrap().claim(true);
            registry.tasks.insert(leg.symbol().into(), leg.clone());
        }
        self.drive_task(leg)
    }

    fn drive_task(&self, leg: Arc<Leg>) -> Result<()> {
        let outcome = leg.drive(
            |plugin| {
                let mut host = leg.as_ref();
                let task = match plugin {
                    Some(task) => task,
                    None => plugin.insert(leg.run.algorithms.start(host)?),
                };
                let _trace =
                    crate::runtime::trace::observe(leg.run.engine.trace_leg(leg.command.leg));
                let result = task.drain(&mut host, Some((&leg.clock, leg.deadline())));
                leg.run.algorithms.save(leg.symbol(), task.memory.clone());
                result
            },
            |s| {
                if s.live() {
                    leg.wake.notify_one();
                }
            },
        );
        if !matches!(outcome, Ok(Yield::Pending)) {
            self.registry().remove_task(&leg);
            leg.close();
        }
        if let Yield::Finished(issue) = outcome? {
            leg.finish(issue);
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
            for slot in ready_batch(self.slots(), |s| s.poll(&mut next).then_some(0)) {
                tokio::task::spawn_blocking(move || slot.dispatch());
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
        for leg in ready_batch(instances, |l| l.poll(inputs.get(&l.api.owner().instance))) {
            self.drive_task(leg)?;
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
            leg.close();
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
