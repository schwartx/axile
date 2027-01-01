use super::{
    abi::Request,
    task::{condition, Execution, Task, Yield},
    Plan,
};
use crate::runtime::{
    conditional::Source,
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
    fn timer_deadline(&self, when: crate::runtime::timing::When) -> Result<f64> {
        let account = self.run.broker.account()?;
        let (us, mono) = account.clock.reading();
        when.deadline(account.market_schedule, self.symbol(), us, mono)
    }
    fn position(&self) -> Result<PositionView> {
        if self.direct() {
            return Ok((
                Some(self.holdings()?),
                Default::default(),
                Default::default(),
            ));
        }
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
    fn orders(&self) -> Result<Vec<u64>> {
        Ok(self.run.engine.driver().strategy_orders(
            &self.run.engine.ledger.lock(),
            &self.run.key,
            self.command.leg,
        )?)
    }
    fn trades(&self, h: Option<u64>) -> Result<Vec<axile_accounting::activity::TradeRow>> {
        Ok(self.run.engine.driver().strategy_trades(
            &self.run.engine.ledger.lock(),
            &self.run.key,
            self.command.leg,
            h,
        )?)
    }
    fn open_stream(&mut self) -> Result<u64> {
        Ok(self.feed.lock().unwrap().open_stream())
    }
    fn close_stream(&mut self, id: u64) -> Result<()> {
        self.feed.lock().unwrap().close_stream(id);
        Ok(())
    }
    fn pop_quote(&mut self, id: u64) -> Result<PriceData> {
        self.feed
            .lock()
            .unwrap()
            .pop_quote(id)
            .ok_or_else(|| Error::invalid("行情流没有未读快照"))
    }
    fn market_trade(&mut self) -> Result<Option<(i64, f64, f64, bool)>> {
        enable_market(self)?;
        Ok(self.feed.lock().unwrap().pop_trade())
    }
    fn volume(&mut self) -> Result<f64> {
        loop {
            let observation = self
                .feed
                .lock()
                .unwrap()
                .volume()
                .map_err(|m| Error::blocked("COMMON.MARKET_DATA.UNAVAILABLE", m))?;
            if let Some(v) = observation {
                return Ok(v);
            }
            self.run
                .require_market_trades(self.symbol())
                .inspect_err(|_| self.feed.lock().unwrap().abort_volume())?;
        }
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
    fn send(&mut self, intent: Intent, deadline: Option<f64>, q: Option<PriceData>) -> Result<u64> {
        self.request(intent, deadline, q.map(Into::into))
    }
    fn protected(
        &mut self,
        order: axile_accounting::engine::QuoteRequest,
        deadline: Option<f64>,
        quote: PriceData,
        input: Value,
    ) -> Result<u64> {
        let plan = serde_json::from_value(input["plan"].clone())?;
        self.request(
            Intent::Submit(order),
            deadline,
            Some(crate::runtime::execution::feed::Decision {
                quote,
                protection: Some(plan),
            }),
        )
    }
    fn protection(&self, op: u32, input: Value) -> Result<Value> {
        let account = self.run.broker.account()?;
        if op == super::abi::PROTECT_POSITION {
            let (long, quantity, average, plan) = serde_json::from_value(input["request"].clone())?;
            let (tick, lots) = {
                let strategies = self.run.strategies.lock().unwrap();
                let state = &strategies[self.symbol()];
                if let Some((row, _)) = &state.instrument {
                    row.check_trading_day(&account)?;
                }
                state.exit_rules()?
            };
            account.protect_position(
                Source::Execution(self.execution_id()),
                self.symbol(),
                long,
                quantity,
                average,
                tick,
                (plan, lots),
            )?;
        } else {
            let id = input["id"]
                .as_str()
                .ok_or_else(|| Error::invalid("缺少保护组编号"))?;
            if op == super::abi::CONDITIONAL_DETAIL {
                return Ok(account.conditional_detail(id)?.unwrap_or(Value::Null));
            }
            account.cancel_protection(Source::Execution(self.execution_id()), id)?;
        }
        Ok(Value::Null)
    }
    fn withdraw(&mut self, ticket: u64) {
        self.run
            .engine
            .driver()
            .withdraw(&self.run.key, self.command.leg, ticket);
        self.feed.lock().unwrap().forget(ticket);
    }
    fn watch(&mut self, r: &Request) -> Result<Watch> {
        // Check readiness and register the wait under the same locks.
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
            condition(
                r,
                if r.op == super::abi::MARKET_TRADE {
                    feed.market_ready()
                } else {
                    feed.quote_ready((r.stream != 0).then_some(r.stream))
                },
            ),
            r.deadline(),
            now,
        )?)
    }
}

fn enable_market(leg: &Leg) -> Result<()> {
    if leg.feed.lock().unwrap().open_market() {
        leg.run
            .require_market_trades(leg.symbol())
            .inspect_err(|_| leg.feed.lock().unwrap().close_market())?;
    }
    Ok(())
}
#[derive(Default)]
struct Running {
    // One owner for each instance, irrespective of its number of tickets.
    owners: HashMap<u64, u64>,
    legs: HashMap<u64, (Leg, Task)>,
}
#[derive(Default)]
pub struct Router {
    plans: Mutex<HashMap<String, Arc<Plan>>>,
    // Freeze a resolved implementation for every symbol using this configuration.
    cache: Mutex<HashMap<(Value, String, String), Arc<Plan>>>,
    pending: Mutex<Running>,
    memory: Mutex<HashMap<String, Value>>,
}
impl Router {
    fn resume(&self, mut leg: Leg, mut task: Task) -> Result<()> {
        let _trace = crate::runtime::trace::observe(leg.run.engine.trace_leg(leg.command.leg));
        let result = task.drive(&mut leg);
        self.memory
            .lock()
            .unwrap()
            .insert(leg.symbol().to_owned(), task.memory.clone());
        match result? {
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
        let plan = if let Some(plan) = cached {
            plan
        } else {
            let plan = Plan::execution(config, broker, model)?;
            self.cache.lock().unwrap().insert(key, plan.clone());
            plan
        };
        let exercise = plan.exercise;
        self.plans.lock().unwrap().insert(symbol.into(), plan);
        Ok(exercise)
    }
    fn launch(self: Arc<Self>, mut leg: Leg) -> Result<()> {
        let plan = self.plans.lock().unwrap().get(leg.symbol()).cloned();
        let Some(plan) = plan else {
            return Err(Error::invalid("算法插件尚未准备"));
        };
        if plan.market_trades {
            enable_market(&leg)?;
        }
        if plan.volume {
            leg.volume()?;
        }
        let inputs = &leg.run.inputs;
        let rules = pricing::rules(inputs.trade_rules.get(leg.symbol()), inputs.quantity);
        let mut task = Task::start(
            plan,
            leg.symbol(),
            &serde_json::to_vec(&rules)?,
            leg.tick_size().unwrap_or_default(),
            Execution::position(&leg)?,
        )?;
        if let Some(memory) = self.memory.lock().unwrap().get(leg.symbol()) {
            task.memory = memory.clone();
        }
        task.attach(&leg)?;
        self.resume(leg, task)
    }
    fn interrupt(&self, id: u64) -> Result<()> {
        let pair = {
            let mut pending = self.pending.lock().unwrap();
            pending.owners.retain(|_, owner| *owner != id);
            pending.legs.remove(&id)
        };
        if let Some((mut leg, mut task)) = pair {
            task.stop(&mut leg);
            leg.feed.lock().unwrap().close();
            leg.finish(None);
        }
        Ok(())
    }
    fn deliver(&self, notices: Vec<Notice>) -> Result<()> {
        let mut ready = Vec::new();
        {
            let mut running = self.pending.lock().unwrap();
            let mut touched = std::collections::HashSet::new();
            for n in notices {
                let Some(id) = running.owners.remove(&n.ticket) else {
                    // Late receipt for a withdrawn operation.
                    continue;
                };
                let (leg, task) = running.legs.get_mut(&id).unwrap();
                leg.feed.lock().unwrap().forget(n.ticket);
                task.complete(&n)?;
                if touched.insert(id) {
                    ready.push(id);
                }
            }
            for (&id, (_, task)) in &mut running.legs {
                if task.wake() && touched.insert(id) {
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
        Ok(())
    }
    fn memory(&self, symbol: &str) -> Result<Value> {
        if let Some(plan) = self.plans.lock().unwrap().get(symbol) {
            let mut memory = self
                .memory
                .lock()
                .unwrap()
                .get(symbol)
                .cloned()
                .unwrap_or_else(|| json!({}));
            if !plan.adapter {
                memory["plugin"] = plan.identity.clone();
            }
            return Ok(memory);
        }
        Ok(json!({}))
    }
    fn close(&self) -> Result<()> {
        let pending = std::mem::take(&mut *self.pending.lock().unwrap());
        for (mut leg, mut task) in pending.legs.into_values() {
            task.stop(&mut leg);
            leg.feed.lock().unwrap().close();
        }
        Ok(())
    }
}
