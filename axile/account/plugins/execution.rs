//! 账户只登记一次执行腿。驱动线程直接交付同批回执，调用插件时不持有登记锁。
use super::*;
use crate::runtime::execution::{
    driver::{Leg, Run},
    feed::Feed,
    native::task::{Task, Yield},
};
use axile_accounting::engine::{Command, Notice};

pub(super) struct Active {
    pub(super) leg: Arc<Leg>,
    // 推进插件时暂借任务，行情与下单校验仍能找到执行腿。
    task: Option<Task>,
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
        {
            let mut map = self.instances.lock().unwrap();
            let p = map.entry(leg.symbol().to_owned()).or_default();
            if p.execution.is_some() {
                return Err(Error::busy("合约正在执行其他插件"));
            }
            p.execution = Some(Active {
                leg: leg.clone(),
                task: None,
            });
        }
        let task = run.algorithms.start(&mut leg)?;
        self.resume(leg, task)
    }

    fn resume(&self, mut leg: Arc<Leg>, mut task: Task) -> Result<()> {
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
        let mut map = self.instances.lock().unwrap();
        let p = map
            .get_mut(symbol)
            .filter(|p| {
                p.execution
                    .as_ref()
                    .is_some_and(|e| Arc::ptr_eq(&e.leg, &leg))
            })
            .ok_or_else(|| Error::unavailable("算法实例已切换"))?;
        match result {
            Yield::Pending => {
                p.execution.as_mut().unwrap().task = Some(task);
                leg.run.control.wake.notify_one();
            }
            Yield::Finished(issue) => {
                p.execution = None;
                if p.binding.is_none() {
                    map.remove(symbol);
                }
                drop(map);
                leg.feed.lock().unwrap().close();
                leg.finish(issue);
            }
        }
        Ok(())
    }

    pub(in crate::runtime) fn advance(&self, owner: u64, notices: Vec<Notice>) -> Result<()> {
        let mut ready = Vec::new();
        {
            let map = self.instances.lock().unwrap();
            let active = map.iter().filter_map(|(symbol, p)| {
                let e = p.execution.as_ref()?;
                (e.leg.run.engine.owner == owner).then_some((symbol, e.task.as_ref()?))
            });
            // 同一实例的回执连续交付，实例按首条回执的顺序推进。已撤回票据直接忽略。
            let mut batches = BTreeMap::new();
            if !notices.is_empty() {
                let mut tickets = active
                    .clone()
                    .flat_map(|(s, t)| t.tickets().map(move |id| (id, s)))
                    .collect::<std::collections::HashMap<_, _>>();
                for n in notices {
                    if let Some(s) = tickets.remove(&n.ticket) {
                        let index = *batches.entry(s).or_insert_with(|| {
                            ready.push((s.clone(), Vec::new()));
                            ready.len() - 1
                        });
                        ready[index].1.push(n);
                    }
                }
            }
            for (s, t) in active {
                if !batches.contains_key(s) && t.needs_wake() {
                    ready.push((s.clone(), Vec::new()));
                }
            }
        }
        for (symbol, batch) in ready {
            let (mut leg, mut task) = {
                let mut map = self.instances.lock().unwrap();
                let Some(e) = map
                    .get_mut(&symbol)
                    .and_then(|p| p.execution.as_mut())
                    .filter(|e| e.leg.run.engine.owner == owner)
                else {
                    continue;
                };
                let Some(task) = e.task.take() else { continue };
                (e.leg.clone(), task)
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
        let mut stale = Vec::new();
        self.instances.lock().unwrap().retain(|_, p| {
            if let Some(e) = p.execution.take_if(|e| e.leg.run.engine.owner == owner) {
                stale.push(e);
            }
            p.binding.is_some() || p.execution.is_some()
        });
        for mut entry in stale {
            if let Some(mut task) = entry.task {
                task.stop(&mut entry.leg);
            }
            entry.leg.feed.lock().unwrap().close();
        }
    }

    pub(in crate::runtime) fn feed(&self, symbol: &str) -> Option<SharedFeed> {
        let map = self.instances.lock().unwrap();
        map.get(symbol)?.feed()
    }

    pub(in crate::runtime) fn volume_lost(&self, trades: bool) {
        let feeds = self
            .instances
            .lock()
            .unwrap()
            .values()
            .filter_map(Participants::feed)
            .collect::<Vec<_>>();
        for feed in feeds {
            feed.lock().unwrap().volume_lost(trades);
        }
    }
}
