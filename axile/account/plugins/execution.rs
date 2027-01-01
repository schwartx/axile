//! Driver 和账户时钟只提供输入。实例串行推进到下一个等待点，空闲时不占用线程。
use super::*;
use crate::runtime::execution::{driver::Run, feed::Feed, native::task};
use axile_accounting::engine::{Command, Notice};
use std::collections::HashMap;

impl Instance {
    fn owner(&self) -> Option<u64> {
        match self {
            Self::Task(leg, _) => Some(leg.run.engine.owner),
            Self::Callback(..) => None,
        }
    }

    // 同批回执优先于后台 WAKE。撤回的票据可能还在 Driver 已完成的批次中。
    fn accept(&self, notice: &Notice) -> bool {
        let Self::Task(leg, task) = self else {
            return false;
        };
        let accepted = task
            .lock()
            .unwrap()
            .as_mut()
            .is_some_and(|t| t.accept(notice));
        if accepted {
            leg.feed.lock().unwrap().forget(notice.ticket);
        }
        accepted
    }
}

impl Registry {
    fn instances(&self, owner: Option<u64>) -> Vec<Arc<Instance>> {
        self.live
            .values()
            .flatten()
            .filter(|i| i.owner() == owner)
            .cloned()
            .collect()
    }
}

impl Runtime {
    pub(in crate::runtime) fn launch(&self, run: Arc<Run>, command: Arc<Command>) -> Result<()> {
        let api = run.engine.driver().trading_api(&run.key, command.leg)?;
        let feed = Arc::new(Mutex::new(Feed::new(&run, api.clone())));
        let leg = Arc::new(Leg {
            run,
            command,
            api,
            feed,
        });
        let instance = self
            .registry()
            .register(Instance::Task(leg, Mutex::default()))?;
        self.drive(&instance)
    }

    fn drive(&self, instance: &Instance) -> Result<()> {
        match instance {
            Instance::Task(leg, task) => {
                let mut state = task.lock().unwrap();
                if state.as_mut().is_some_and(|t| !t.ready()) {
                    return Ok(());
                }
                let mut host = leg.clone();
                let t = match state.as_mut() {
                    Some(t) => t,
                    None => {
                        let started = leg
                            .run
                            .algorithms
                            .start(&mut host)
                            .inspect_err(|_| self.registry().remove(&leg.api))?;
                        state.insert(Box::new(started))
                    }
                };
                let _trace =
                    crate::runtime::trace::observe(leg.run.engine.trace_leg(leg.command.leg));
                let clock = &leg.run.control.clock;
                let end = clock.time_us().saturating_add(CALLBACK_TIMEOUT_US);
                let result = t.drain(&mut host, Some((clock, end)));
                leg.run.algorithms.save(leg.symbol(), t.memory.clone());
                // 失败也要立即注销唤醒和挂起票据，不能等其他合约的柜台请求收尾。
                if !matches!(result, Ok(Yield::Pending)) {
                    self.registry().remove(&leg.api);
                }
                match result? {
                    Yield::Pending => leg.run.control.wake.notify_one(),
                    Yield::Finished(issue) => leg.finish(issue),
                }
            }
            Instance::Callback(slot, plugin) => {
                let mut plugin = plugin.lock().unwrap();
                if let Err(e) = task::run_ready(|| slot.deliver(&mut plugin)) {
                    slot.fail(e.message);
                }
            }
        }
        Ok(())
    }

    pub(in crate::runtime) fn advance(
        self: &Arc<Self>,
        owner: Option<u64>,
        notices: Vec<Notice>,
    ) -> Result<Option<i64>> {
        let mut instances = self.registry().instances(owner);
        if !notices.is_empty() {
            let mut targets: HashMap<_, _> = instances
                .iter()
                .enumerate()
                .map(|(index, i)| (i.api().owner().instance, (index, usize::MAX)))
                .collect();
            for (rank, n) in notices.iter().enumerate() {
                if let Some((index, first)) = targets.get_mut(&n.instance) {
                    if instances[*index].accept(n) {
                        *first = (*first).min(rank);
                    }
                }
            }
            // 同一实例连续处理整批输入，只有 WAKE 的实例仍按原合约顺序排在最后。
            instances.sort_by_key(|i| targets[&i.api().owner().instance].1);
        }
        let mut next = None;
        for i in instances {
            // 执行线程同步处理同批回执。账户时钟不能阻塞在插件、额度或柜台上。
            if let Some(slot) = i.slot() {
                let (due, ready) = slot.poll();
                if let Some(at) = due {
                    next = Some(next.map_or(at, |n: i64| n.min(at)));
                }
                if ready {
                    let runtime = self.clone();
                    tokio::task::spawn_blocking(move || runtime.drive(&i));
                }
            } else {
                self.drive(&i)?;
            }
        }
        Ok(next)
    }

    pub(in crate::runtime) fn release(&self, owner: Option<u64>) {
        let mut registry = self.registry();
        let instances = registry.instances(owner);
        for i in &instances {
            registry.remove(i.api());
        }
        // 析构可能回调交易引擎，先释放登记锁。
        drop(registry);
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
            .filter_map(|i| i.feed())
            .collect::<Vec<_>>();
        for feed in feeds {
            feed.lock().unwrap().volume_lost(trades);
        }
    }
}
