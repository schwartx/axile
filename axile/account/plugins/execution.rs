//! Driver 和账户时钟只提供输入。实例串行推进到下一个等待点，空闲时不占用线程。
use super::*;
use crate::runtime::execution::{driver::Run, feed::Feed, native::task};
use axile_accounting::engine::{Command, Notice, PluginInstanceId};
use std::collections::HashMap;

enum Instance {
    Task(Arc<Leg>),
    Callback(Arc<Slot>),
}

impl Instance {
    // 只收输入，不执行插件。返回首条有效回执的次序，定时和自主唤醒排在回执之后。
    fn poll(
        &self,
        inputs: &HashMap<PluginInstanceId, Vec<(usize, &Notice)>>,
        next: &mut Option<i64>,
    ) -> Option<usize> {
        let mut rank = usize::MAX;
        let ready = match self {
            Self::Task(leg) => {
                let mut state = leg.task.lock().unwrap();
                let task = state.as_mut()?;
                for &(index, notice) in inputs.get(&leg.api.owner().instance).into_iter().flatten()
                {
                    if task.accept(notice) {
                        leg.feed.lock().unwrap().forget(notice.ticket);
                        rank = rank.min(index);
                    }
                }
                task.ready()
            }
            Self::Callback(slot) => slot.poll(next),
        };
        ready.then_some(rank)
    }
}

impl Registry {
    fn instances(&self, owner: Option<u64>) -> Vec<Instance> {
        match owner {
            Some(id) => self
                .tasks
                .values()
                .filter(|l| l.run.engine.owner == id)
                .cloned()
                .map(Instance::Task)
                .collect(),
            None => self.slots().cloned().map(Instance::Callback).collect(),
        }
    }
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
        let leg = Arc::new(Leg {
            run,
            command,
            api,
            feed,
            task: Mutex::default(),
        });
        {
            let mut registry = self.registry();
            if registry.tasks.contains_key(leg.symbol()) {
                return Err(Error::busy("合约已有运行任务"));
            }
            registry.tasks.insert(leg.symbol().into(), leg.clone());
        }
        self.drive(Instance::Task(leg))
    }

    fn drive(&self, instance: Instance) -> Result<()> {
        match instance {
            Instance::Task(leg) => {
                let mut state = leg.task.lock().unwrap();
                let mut host = leg.as_ref();
                let t = match state.as_mut() {
                    Some(t) => t,
                    None => {
                        let started = leg
                            .run
                            .algorithms
                            .start(host)
                            .inspect_err(|_| self.registry().remove_task(&leg))?;
                        state.insert(started)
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
                    self.registry().remove_task(&leg);
                }
                match result? {
                    Yield::Pending => leg.run.control.wake.notify_one(),
                    Yield::Finished(issue) => leg.finish(issue),
                }
            }
            Instance::Callback(slot) => {
                let mut plugin = slot.plugin.lock().unwrap();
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
        let mut inputs = HashMap::<_, Vec<_>>::new();
        for (index, n) in notices.iter().enumerate() {
            inputs.entry(n.instance).or_default().push((index, n));
        }
        // 同一批次先收齐输入，再按首条有效回执的顺序运行。空闲实例不进入执行阶段。
        let mut next = None;
        let instances = self.registry().instances(owner);
        let mut ready = Vec::new();
        for instance in instances {
            if let Some(rank) = instance.poll(&inputs, &mut next) {
                ready.push((rank, instance));
            }
        }
        if !inputs.is_empty() {
            ready.sort_by_key(|(rank, _)| *rank);
        }
        for (_, instance) in ready {
            // Driver 必须等本批执行完，账户时钟必须能继续撤权、处理其他实例。
            if owner.is_some() {
                self.drive(instance)?;
            } else {
                let runtime = self.clone();
                tokio::task::spawn_blocking(move || runtime.drive(instance));
            }
        }
        Ok(next)
    }

    pub(in crate::runtime) fn release(&self, owner: u64) {
        // 析构可能回调交易引擎，先释放登记锁。
        let _retired: Vec<_> = self
            .registry()
            .tasks
            .extract_if(.., |_, l| l.run.engine.owner == owner)
            .collect();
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
