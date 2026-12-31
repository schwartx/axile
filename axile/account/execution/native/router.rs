use super::{
    abi::Request,
    task::{condition, Execution, Task, Yield},
    Plan,
};
use crate::runtime::{
    execution::{
        driver::{Algorithms, Leg},
        pricing,
    },
    price::{validation::Validation, PriceData},
    Error, Result,
};
use axile_accounting::engine::{Intent, Notice, OrderView, PositionView, Watch};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

impl Execution for Leg {
    fn now(&self) -> f64 {
        Leg::now(self)
    }
    fn position(&self) -> Result<PositionView> {
        Ok(Leg::position(self)?)
    }
    fn order(&self, h: u64) -> Result<OrderView> {
        Ok(self.run.engine.driver().strategy_order(
            &self.run.engine.ledger.lock(),
            &self.run.key,
            self.command.leg,
            h,
        )?)
    }
    fn quote(&mut self) -> Result<PriceData> {
        let account = self.run.broker.account()?;
        if account.plugin.manifest["signal"] == true {
            self.run.refresh_signal_quote(self.symbol())?
        }
        let data = self.feed.lock().unwrap().latest();
        if let Some(reason) =
            Validation::new(&account).error(self.symbol(), data.as_ref(), "sizing")
        {
            return Err(Error::blocked("COMMON.MARKET_DATA.UNAVAILABLE", reason));
        }
        data.ok_or_else(|| Error::blocked("COMMON.MARKET_DATA.UNAVAILABLE", "缺少行情快照"))
    }
    fn send(&mut self, intent: Intent, deadline: f64, q: Option<PriceData>) -> Result<u64> {
        self.feed.lock().unwrap().request(intent, Some(deadline), q)
    }
    fn withdraw(&mut self, ticket: u64) {
        self.run
            .engine
            .driver()
            .withdraw(&self.run.key, self.command.leg, ticket);
        self.feed.lock().unwrap().forget(ticket);
    }
    fn watch(&mut self, r: &Request) -> Result<Watch> {
        // Consume/check/register under the same lock order as the Python adapter.
        let feed = self.feed.lock().unwrap();
        let mut driver = self.run.engine.driver();
        let mut book = self.run.engine.ledger.lock();
        let now = self
            .run
            .control
            .stop_requested(book.interruption())
            .is_none()
            .then(|| self.now());
        Ok(driver.watch(
            &mut book,
            &self.run.key,
            self.command.leg,
            condition(r, feed.quote_ready(None)),
            Some(r.deadline),
            now,
        )?)
    }
}

#[derive(Default)]
struct Running {
    // One owner for each instance, irrespective of its number of tickets.
    owners: HashMap<u64, u64>,
    legs: HashMap<u64, (Leg, Task)>,
}
pub struct Router {
    python: Arc<dyn Algorithms>,
    uses_python: std::sync::atomic::AtomicBool,
    plans: Mutex<HashMap<String, Arc<Plan>>>,
    // Freeze a resolved implementation for every symbol using this configuration.
    cache: Mutex<HashMap<(Value, String, String), Arc<Plan>>>,
    pending: Mutex<Running>,
}
impl Router {
    pub fn new(python: Arc<dyn Algorithms>) -> Self {
        Self {
            python,
            uses_python: std::sync::atomic::AtomicBool::new(false),
            plans: Mutex::default(),
            cache: Mutex::default(),
            pending: Mutex::default(),
        }
    }
    fn resume(&self, mut leg: Leg, mut task: Task) -> Result<()> {
        let _trace = crate::runtime::trace::observe(leg.run.engine.trace_leg(leg.command.leg));
        match task.drive(&mut leg)? {
            Yield::Pending => {
                leg.run.control.wake.notify_one();
                let mut running = self.pending.lock().unwrap();
                let id = leg.command.leg;
                running.owners.extend(task.tickets().map(|t| (t, id)));
                running.legs.insert(id, (leg, task));
            }
            Yield::Finished(issue) => {
                leg.feed.lock().unwrap().close();
                leg.finish(issue);
            }
        }
        Ok(())
    }
}
impl Algorithms for Router {
    fn prepare(&self, symbol: &str, config: &Value, broker: &str, model: &str) -> Result<bool> {
        let key = (config.clone(), broker.to_owned(), model.to_owned());
        let cached = self.cache.lock().unwrap().get(&key).cloned();
        let selected = if let Some(plan) = cached {
            Some(plan)
        } else {
            let plan = Plan::resolve(config, broker, model)?;
            if let Some(p) = &plan {
                self.cache.lock().unwrap().insert(key, p.clone());
            }
            plan
        };
        if let Some(plan) = selected {
            self.plans.lock().unwrap().insert(symbol.into(), plan);
            return Ok(false);
        }
        self.plans.lock().unwrap().remove(symbol);
        self.uses_python
            .store(true, std::sync::atomic::Ordering::Release);
        self.python.prepare(symbol, config, broker, model)
    }
    fn launch(self: Arc<Self>, leg: Leg) -> Result<()> {
        let plan = self.plans.lock().unwrap().get(leg.symbol()).cloned();
        let Some(plan) = plan else {
            return self.python.clone().launch(leg);
        };
        let inputs = &leg.run.inputs;
        let rules = pricing::rules(inputs.trade_rules.get(leg.symbol()), inputs.quantity);
        let task = Task::start(
            plan,
            leg.symbol(),
            &serde_json::to_vec(&rules)?,
            leg.tick_size().unwrap_or_default(),
            leg.position()?,
        )?;
        self.resume(leg, task)
    }
    fn deliver(&self, notices: Vec<Notice>) -> Result<()> {
        let mut python = Vec::new();
        let mut ready = Vec::new();
        {
            let mut running = self.pending.lock().unwrap();
            let mut touched = std::collections::HashSet::new();
            for n in notices {
                let Some(id) = running.owners.remove(&n.ticket) else {
                    python.push(n);
                    continue;
                };
                let (leg, task) = running.legs.get_mut(&id).unwrap();
                leg.feed.lock().unwrap().forget(n.ticket);
                task.complete(&n)?;
                if touched.insert(id) {
                    ready.push(id);
                }
            }
        }
        // Drain one leg at a time in first-notice order, outside the mutex.
        for id in ready {
            let (leg, task) = {
                let mut running = self.pending.lock().unwrap();
                let pair = running.legs.remove(&id).unwrap();
                for t in pair.1.tickets() {
                    running.owners.remove(&t);
                }
                pair
            };
            self.resume(leg, task)?;
        }
        if python.is_empty() || !self.uses_python.load(std::sync::atomic::Ordering::Acquire) {
            Ok(())
        } else {
            self.python.deliver(python)
        }
    }
    fn memory(&self, symbol: &str) -> Result<Value> {
        if let Some(plan) = self.plans.lock().unwrap().get(symbol) {
            return Ok(json!({"plugin":plan.identity}));
        }
        self.python.memory(symbol)
    }
    fn close(&self) -> Result<()> {
        let pending = std::mem::take(&mut *self.pending.lock().unwrap());
        for (mut leg, mut task) in pending.legs.into_values() {
            task.stop(&mut leg);
            leg.feed.lock().unwrap().close();
        }
        if self.uses_python.load(std::sync::atomic::Ordering::Acquire) {
            self.python.close()
        } else {
            Ok(())
        }
    }
}
