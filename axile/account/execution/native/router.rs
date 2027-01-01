use super::{
    abi::Request,
    task::{condition, Execution, Task},
    Plan,
};
use crate::runtime::{
    execution::{driver::Leg, pricing},
    price::{validation::Validation, PriceData},
    Error, Result,
};
use axile_accounting::engine::{Intent, OrderView, PositionView, Watch};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

impl Execution for Arc<Leg> {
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
        Ok(self
            .api
            .order(&self.run.engine.driver(), &self.run.engine.ledger.lock(), h)?)
    }
    fn orders(&self) -> Result<Vec<u64>> {
        Ok(self
            .api
            .orders(&self.run.engine.driver(), &self.run.engine.ledger.lock())?)
    }
    fn trades(&self, h: Option<u64>) -> Result<Vec<axile_accounting::activity::TradeRow>> {
        Ok(self
            .api
            .trades(&self.run.engine.driver(), &self.run.engine.ledger.lock(), h)?)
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
        self.request(intent, deadline, q)
    }
    fn withdraw(&mut self, ticket: u64) {
        self.api.withdraw(&mut self.run.engine.driver(), ticket);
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
        Ok(self.api.watch(
            &mut driver,
            &mut book,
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
// 本轮选定的插件版本与算法输出。插件实例和未完成请求由账户登记。
#[derive(Default)]
pub struct Plans {
    plans: Mutex<HashMap<String, Arc<Plan>>>,
    // Freeze a resolved implementation for every symbol using this configuration.
    cache: Mutex<HashMap<(Value, String, String), Arc<Plan>>>,
    memory: Mutex<HashMap<String, Value>>,
}
impl Plans {
    pub(in crate::runtime) fn prepare(
        &self,
        symbol: &str,
        config: &Value,
        broker: &str,
        model: &str,
    ) -> Result<bool> {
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
    pub(in crate::runtime) fn start(&self, leg: &mut Arc<Leg>) -> Result<Task> {
        let plan = self.plans.lock().unwrap().get(leg.symbol()).cloned();
        let Some(plan) = plan else {
            return Err(Error::invalid("算法插件尚未准备"));
        };
        if plan.market_trades {
            enable_market(leg)?;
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
            Execution::position(leg)?,
        )?;
        if let Some(memory) = self.memory.lock().unwrap().get(leg.symbol()) {
            task.memory = memory.clone();
        }
        task.attach(leg)?;
        Ok(task)
    }
    pub(in crate::runtime) fn save(&self, symbol: &str, memory: Value) {
        self.memory.lock().unwrap().insert(symbol.into(), memory);
    }
    pub(in crate::runtime) fn memory(&self, symbol: &str) -> Result<Value> {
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
}
