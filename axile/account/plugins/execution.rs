//! 账户只登记一次执行腿。驱动线程直接交付同批回执，调用插件时不持有登记锁。
use super::*;
use crate::runtime::execution::{
    driver::{Leg, Run},
    feed::Feed,
    native::task::{Task, Yield},
};
use axile_accounting::engine::{Command, Notice};

impl Registry {
    fn tasks(&self, owner: u64) -> impl Iterator<Item = (&Arc<Leg>, &Task)> {
        self.live.values().flatten().filter_map(move |i| match i {
            Instance::Task(leg, Some(t)) if leg.run.engine.owner == owner => {
                Some((leg, t.as_ref()))
            }
            _ => None,
        })
    }

    fn task(&mut self, leg: &Leg) -> Option<&mut Option<Box<Task>>> {
        self.live
            .get_mut(leg.symbol())?
            .iter_mut()
            .find_map(|i| match i {
                Instance::Task(l, t) if l.api.owner().instance == leg.api.owner().instance => {
                    Some(t)
                }
                _ => None,
            })
    }
}

impl Runtime {
    pub(in crate::runtime) fn launch(&self, run: Arc<Run>, command: Arc<Command>) -> Result<()> {
        let api = run.engine.driver().trading_api(&run.key, command.leg)?;
        let feed = Arc::new(Mutex::new(Feed::new(&run, api.clone())));
        let mut leg = Arc::new(Leg {
            run: run.clone(),
            command,
            api,
            feed,
        });
        self.registry()
            .register(Instance::Task(leg.clone(), None))?;
        let task = run.algorithms.start(&mut leg)?;
        self.resume(leg, Box::new(task))
    }

    fn resume(&self, mut leg: Arc<Leg>, mut task: Box<Task>) -> Result<()> {
        let _trace = crate::runtime::trace::observe(leg.run.engine.trace_leg(leg.command.leg));
        let end = self.clock.time_us().saturating_add(CALLBACK_TIMEOUT_US);
        let result = task.drive(&mut leg);
        let symbol = leg.symbol();
        leg.run.algorithms.save(symbol, task.memory.clone());
        let result = result?;
        if self.clock.time_us() >= end {
            task.stop(&mut leg);
            return Err(Error::unavailable("插件回调超时"));
        }
        match result {
            Yield::Pending => {
                let mut registry = self.registry();
                let Some(pending) = registry.task(&leg) else {
                    drop(registry);
                    task.stop(&mut leg);
                    return Err(Error::unavailable("算法实例已切换"));
                };
                *pending = Some(task);
                leg.run.control.wake.notify_one();
            }
            Yield::Finished(issue) => {
                self.registry().remove(&leg.api);
                leg.finish(issue);
            }
        }
        Ok(())
    }

    pub(in crate::runtime) fn advance(&self, owner: u64, notices: Vec<Notice>) -> Result<()> {
        let mut ready = Vec::new();
        {
            let map = self.registry();
            // 同一实例的回执连续交付，实例按首条回执的顺序推进。已撤回票据直接忽略。
            let mut batches = BTreeMap::new();
            if !notices.is_empty() {
                let mut tickets = map
                    .tasks(owner)
                    .flat_map(|(s, t)| t.tickets().map(move |id| (id, s)))
                    .collect::<std::collections::HashMap<_, _>>();
                for n in notices {
                    if let Some(s) = tickets.remove(&n.ticket) {
                        let index = *batches.entry(s.symbol()).or_insert_with(|| {
                            ready.push((s.clone(), Vec::new()));
                            ready.len() - 1
                        });
                        ready[index].1.push(n);
                    }
                }
            }
            for (s, t) in map.tasks(owner) {
                if !batches.contains_key(s.symbol()) && t.needs_wake() {
                    ready.push((s.clone(), Vec::new()));
                }
            }
        }
        for (mut leg, batch) in ready {
            let Some(mut task) = self.registry().task(&leg).and_then(Option::take) else {
                continue;
            };
            for n in batch {
                leg.feed.lock().unwrap().forget(n.ticket);
                if let Err(err) = task.complete(&n) {
                    task.stop(&mut leg);
                    return Err(err);
                }
            }
            task.wake();
            self.resume(leg, task)?;
        }
        Ok(())
    }

    pub(in crate::runtime) fn release(&self, owner: u64) {
        let stale = self
            .registry()
            .extract(|i| matches!(i, Instance::Task(l, _) if l.run.engine.owner == owner));
        drop(stale);
    }

    pub(in crate::runtime) fn feed(&self, symbol: &str) -> Option<SharedFeed> {
        self.registry().feed(symbol)
    }

    pub(in crate::runtime) fn volume_lost(&self, trades: bool) {
        let feeds = self
            .registry()
            .live
            .values()
            .flatten()
            .filter_map(Instance::feed)
            .collect::<Vec<_>>();
        for feed in feeds {
            feed.lock().unwrap().volume_lost(trades);
        }
    }
}
