//! Driver 和账户时钟只提供输入。实例串行推进到下一个等待点，空闲时不占用线程。
use super::*;
use crate::runtime::execution::{
    driver::{ExecutionLeg, Run},
    native::algorithm::Algorithm,
};
use axile_accounting::engine::{Action, Command, Notice};
use std::collections::HashMap;

impl Leg {
    fn poll(&self, inputs: Option<&Vec<(usize, &Notice)>>) -> Option<usize> {
        let mut market = self.market.lock().unwrap();
        let mut plugin = self.plugin.lock().unwrap();
        let algorithm = plugin.as_mut()?;
        let mut rank = usize::MAX;
        for &(index, notice) in inputs.into_iter().flatten() {
            if algorithm.accept(notice) {
                market.forget(notice.ticket);
                rank = rank.min(index);
            }
        }
        algorithm.ready().then_some(rank)
    }
}

impl Account {
    pub(in crate::runtime) async fn schedule_plugins(
        &self,
        run: &Arc<Run>,
        notices: &[Notice],
        commands: Vec<Command>,
        mut broker: impl FnMut(Command),
    ) -> Result<()> {
        // 首条有效回执决定同批顺序。纯插件唤醒没有回执，也要检查一次。
        let mut inputs = HashMap::<_, Vec<_>>::new();
        for (index, n) in notices.iter().enumerate() {
            inputs.entry(n.instance).or_default().push((index, n));
        }
        let legs: Vec<_> = self
            .plugins
            .registry()
            .tasks
            .values()
            .filter(|l| Arc::ptr_eq(&l.run, run))
            .cloned()
            .collect();
        let mut ready: Vec<_> = legs
            .into_iter()
            .filter_map(|leg| {
                leg.poll(inputs.get(&leg.api.owner().instance))
                    .map(|rank| (rank, leg))
            })
            .collect();
        ready.sort_by_key(|(rank, _)| *rank);

        // 连续启动合为一次派发，不能跨过中间的柜台命令。
        let mut commands = commands.into_iter().peekable();
        loop {
            let mut starts = Vec::new();
            while let Some(cmd) = commands.next_if(|c| matches!(c.action, Action::Launch)) {
                starts.push(cmd.leg);
            }
            if !ready.is_empty() || !starts.is_empty() {
                let runtime = self.plugins.clone();
                let run = run.clone();
                let batch = std::mem::take(&mut ready);
                let (done, result) = oneshot::channel();
                let job = crate::runtime::trace::Operation::capture(move || {
                    let _ = done.send(runtime.execute(&run, batch, starts));
                });
                self.plugin_jobs
                    .send(Box::new(job))
                    .await
                    .map_err(|_| Error::unavailable("账户插件调度已停止"))?;
                result
                    .await
                    .map_err(|_| Error::internal("插件执行中断"))??;
            }
            let Some(cmd) = commands.next() else {
                return Ok(());
            };
            broker(cmd);
        }
    }
}

impl Runtime {
    fn launch(&self, run: Arc<Run>, id: u64) -> Result<(Arc<Leg>, Box<Algorithm>)> {
        run.trace_owner(id);
        let api = run.engine.driver().trading_api(&run.key, id)?;
        let leg = Arc::new(Task {
            api,
            clock: run.control.clock.clone(),
            wake: run.control.wake.clone(),
            host: ExecutionLeg {
                run,
                market: Mutex::default(),
            },
            plugin: Mutex::new(None),
        });
        {
            let mut registry = self.registry();
            if registry.tasks.contains_key(leg.symbol()) {
                return Err(Error::busy("合约已有运行任务"));
            }
            registry.tasks.insert(leg.symbol().into(), leg.clone());
        }
        let algorithm = leg.run.algorithms.start(&leg)?;
        Ok((leg, Box::new(algorithm)))
    }

    fn execute(
        &self,
        run: &Arc<Run>,
        ready: Vec<(usize, Arc<Leg>)>,
        starts: Vec<u64>,
    ) -> Result<()> {
        let resumed = ready.into_iter().map(|(_, leg)| {
            let algorithm = leg
                .take()
                .ok_or_else(|| Error::internal("执行腿已被取走"))?;
            Ok((leg, algorithm))
        });
        let starting = starts.into_iter().map(|id| self.launch(run.clone(), id));
        for item in resumed.chain(starting) {
            let (leg, algorithm) = item?;
            let _trace = crate::runtime::trace::observe(run.engine.trace_leg(leg.id()));
            let outcome = leg.resume(algorithm, |algorithm| {
                let result = algorithm.drive(&mut leg.as_ref(), Some((&leg.clock, leg.deadline())));
                run.algorithms.save(leg.symbol(), algorithm.memory.clone());
                result
            })?;
            if let Yield::Finished(issue) = outcome {
                self.registry().tasks.remove(leg.symbol());
                run.engine
                    .driver()
                    .strategy_finished(&run.key, leg.id(), issue)?;
            }
        }
        run.control.wake.notify_one();
        Ok(())
    }

    pub(in crate::runtime) fn release(&self, owner: u64) {
        // 撤销挂起票据需要回调交易引擎，先释放登记锁。
        let retired: Vec<_> = self
            .registry()
            .tasks
            .extract_if(.., |_, l| l.run.engine.owner == owner)
            .collect();
        for (_, leg) in retired {
            if let Some(mut algorithm) = leg.take() {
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
            leg.market.lock().unwrap().volume_lost(trades);
        }
    }
}
