//! 账户按合约登记算法。只在收发事件时借用执行任务，不让任务结束清除其他实例。
use super::*;
use crate::runtime::execution::{
    driver::{Leg, Run},
    feed::{Feed, SharedFeed},
    native::task::{Task, Yield},
};
use axile_accounting::engine::Command;

pub(super) struct Active {
    owner: u64,
    slot: Arc<Slot>,
    feed: SharedFeed,
    // 取出后释放注册表锁再进入插件。行情仍可写入同一条 Feed。
    pending: Option<Algorithm>,
}

struct Algorithm {
    leg: Leg,
    task: Task,
    result: Yield,
}

impl slot::Handler for Algorithm {
    fn on_event(&mut self, input: &Delivery, _: &mut Context) -> Result<()> {
        let Event::Advance(notices) = &input.event else {
            return Err(Error::internal("无效的执行事件"));
        };
        for notice in notices {
            self.leg.feed.lock().unwrap().forget(notice.ticket);
            self.task.complete(notice)?;
        }
        self.task.wake();
        self.result = self.task.drive(&mut self.leg)?;
        Ok(())
    }
}

impl Active {
    fn stop(self) {
        self.slot.stop();
        if let Some(mut plugin) = self.pending {
            plugin.task.stop(&mut plugin.leg);
        }
        self.feed.lock().unwrap().close();
    }
}

impl Runtime {
    pub(in crate::runtime) fn launch(
        &self,
        run: Arc<Run>,
        command: Arc<Command>,
        api: TradingApi,
    ) -> Result<()> {
        let symbol = command.symbol.clone();
        let slot = self.slot(api.clone(), Checkpoint::default(), false);
        let feed = Arc::new(Mutex::new(Feed::new(&run, api.clone())));
        {
            let mut map = self.executing.lock().unwrap();
            if map.contains_key(&symbol) {
                return Err(Error::busy("合约正在执行其他插件"));
            }
            map.insert(
                symbol,
                Active {
                    owner: run.engine.owner,
                    slot: slot.clone(),
                    feed: feed.clone(),
                    pending: None,
                },
            );
        }
        let mut leg = Leg {
            run: run.clone(),
            command,
            api,
            feed,
        };
        let task = run.algorithms.start(&mut leg)?;
        self.resume(
            slot,
            Algorithm {
                leg,
                task,
                result: Yield::Pending,
            },
            Vec::new(),
        )
    }

    fn resume(&self, slot: Arc<Slot>, mut plugin: Algorithm, notices: Vec<Notice>) -> Result<()> {
        let _trace =
            crate::runtime::trace::observe(plugin.leg.run.engine.trace_leg(plugin.leg.command.leg));
        let symbol = plugin.leg.symbol().to_owned();
        let result = slot.advance(notices, &mut plugin);
        plugin
            .leg
            .run
            .algorithms
            .save(&symbol, plugin.task.memory.clone());
        if let Err(e) = result {
            plugin.task.stop(&mut plugin.leg);
            return Err(e);
        }
        let mut map = self.executing.lock().unwrap();
        let current = map
            .get_mut(&symbol)
            .filter(|entry| Arc::ptr_eq(&entry.slot, &slot))
            .ok_or_else(|| Error::unavailable("算法实例已切换"))?;
        match plugin.result {
            Yield::Pending => {
                plugin.leg.run.control.wake.notify_one();
                current.pending = Some(plugin);
            }
            Yield::Finished(issue) => {
                let entry = map.remove(&symbol).unwrap();
                drop(map);
                entry.stop();
                plugin.leg.finish(issue);
            }
        }
        Ok(())
    }

    pub(in crate::runtime) fn advance(&self, owner: u64, notices: Vec<Notice>) -> Result<()> {
        let (order, mut batches) = {
            let map = self.executing.lock().unwrap();
            let owned = map
                .iter()
                .filter(|(_, v)| v.owner == owner)
                .filter_map(|(symbol, v)| Some((symbol, &v.pending.as_ref()?.task)));
            let mut order = Vec::new();
            let mut batches = BTreeMap::new();
            if !notices.is_empty() {
                let mut tickets = owned
                    .clone()
                    .flat_map(|(s, t)| t.tickets().map(move |id| (id, s)))
                    .collect::<std::collections::HashMap<_, _>>();
                for n in notices {
                    // 同一实例按回执顺序推进。撤回的请求可能有迟到回执。
                    if let Some(symbol) = tickets.remove(&n.ticket) {
                        let batch = batches.entry(symbol.clone()).or_insert_with(Vec::new);
                        if batch.is_empty() {
                            order.push(symbol.clone());
                        }
                        batch.push(n);
                    }
                }
            }
            for (symbol, task) in owned {
                if !batches.contains_key(symbol) && task.needs_wake() {
                    order.push(symbol.clone());
                }
            }
            (order, batches)
        };
        // 逐个取出。出错时其余任务仍在账户上，能正常撤回待办并执行 stop。
        for symbol in order {
            let (slot, plugin) = {
                let mut map = self.executing.lock().unwrap();
                let Some(entry) = map.get_mut(&symbol).filter(|v| v.owner == owner) else {
                    continue;
                };
                let Some(plugin) = entry.pending.take() else {
                    continue;
                };
                (entry.slot.clone(), plugin)
            };
            self.resume(slot, plugin, batches.remove(&symbol).unwrap_or_default())?;
        }
        Ok(())
    }

    pub(in crate::runtime) fn release(&self, owner: u64) {
        let stale = self
            .executing
            .lock()
            .unwrap()
            .extract_if(.., |_, v| v.owner == owner)
            .map(|(_, v)| v)
            .collect::<Vec<_>>();
        for entry in stale {
            entry.stop();
        }
    }

    pub(in crate::runtime) fn decision(
        &self,
        owner: u64,
        symbol: &str,
        leg: u64,
        ticket: u64,
    ) -> Option<Arc<PriceData>> {
        let feed = self
            .executing
            .lock()
            .unwrap()
            .get(symbol)
            .filter(|e| e.owner == owner && e.slot.api.leg() == Some(leg))?
            .feed
            .clone();
        let value = feed.lock().unwrap().decision(ticket);
        value
    }

    pub(in crate::runtime) fn feed(&self, symbol: &str) -> Option<SharedFeed> {
        self.executing
            .lock()
            .unwrap()
            .get(symbol)
            .map(|entry| entry.feed.clone())
    }

    pub(in crate::runtime) fn volume_lost(&self, trades: bool) {
        let feeds = self
            .executing
            .lock()
            .unwrap()
            .values()
            .map(|e| e.feed.clone())
            .collect::<Vec<_>>();
        for feed in feeds {
            feed.lock().unwrap().volume_lost(trades);
        }
    }
}
