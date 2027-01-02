use super::{
    abi::Request,
    algorithm::{condition, Algorithm, Execution},
    Plan,
};
use crate::runtime::{
    execution::{driver::Leg, pricing},
    price::{validation::Validation, PriceData},
    Error, Result,
};
use axile_accounting::engine::{Intent, OrderView, PositionView, TradingPermission, Watch};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

impl Execution for &Leg {
    fn now(&self) -> f64 {
        self.run.control.clock.monotonic()
    }
    fn timer_deadline(&self, when: crate::runtime::timing::When) -> Result<f64> {
        let account = self.run.broker.account()?;
        let (us, mono) = account.clock.reading();
        when.deadline(account.market_schedule, self.symbol(), us, mono)
    }
    fn position(&self) -> Result<PositionView> {
        Ok(position(self)?.1)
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
        Ok(self.inbox.lock().unwrap().open_stream())
    }
    fn close_stream(&mut self, id: u64) -> Result<()> {
        self.inbox.lock().unwrap().close_stream(id);
        Ok(())
    }
    fn pop_quote(&mut self, id: u64) -> Result<PriceData> {
        self.inbox
            .lock()
            .unwrap()
            .pop_quote(id)
            .ok_or_else(|| Error::invalid("行情流没有未读快照"))
    }
    fn market_trade(&mut self) -> Result<Option<(i64, f64, f64, bool)>> {
        enable_market(self)?;
        Ok(self
            .inbox
            .lock()
            .unwrap()
            .ticks
            .as_mut()
            .and_then(|q| q.pop_front()))
    }
    fn volume(&mut self) -> Result<f64> {
        loop {
            let observation = self
                .inbox
                .lock()
                .unwrap()
                .volume
                .read(self)
                .map_err(|m| Error::blocked("COMMON.MARKET_DATA.UNAVAILABLE", m))?;
            if let Some(v) = observation {
                return Ok(v);
            }
            self.run
                .require_market_trades(self.symbol())
                .inspect_err(|_| self.inbox.lock().unwrap().volume = Default::default())?;
        }
    }
    fn quote(&mut self) -> Result<PriceData> {
        let account = self.run.broker.account()?;
        if account.plugin.manifest["signal"] == true {
            self.run.refresh_signal_quote(self.symbol())?
        }
        let data = self.inbox.lock().unwrap().latest(self);
        if let Some(reason) =
            Validation::new(&account).error(self.symbol(), data.as_ref(), "sizing")
        {
            return Err(Error::blocked("COMMON.MARKET_DATA.UNAVAILABLE", reason));
        }
        data.ok_or_else(|| Error::blocked("COMMON.MARKET_DATA.UNAVAILABLE", "缺少行情快照"))
    }
    fn send(&mut self, intent: Intent, deadline: Option<f64>, q: Option<PriceData>) -> Result<u64> {
        // 释放任务锁前把本次委托的决策快照绑定到票据。
        let engine = &self.run.engine;
        let mut market = self.inbox.lock().unwrap();
        let ticket = self.api.request(
            &mut engine.driver(),
            &mut engine.ledger.lock(),
            intent,
            deadline,
        )?;
        if let Some(quote) = q {
            market.decisions.insert(ticket, Arc::new(quote));
        }
        Ok(ticket)
    }
    fn withdraw(&mut self, ticket: u64) {
        self.api.withdraw(&mut self.run.engine.driver(), ticket);
        self.inbox.lock().unwrap().decisions.remove(&ticket);
    }
    fn watch(&mut self, r: &Request) -> Result<Watch> {
        // Check readiness and register the wait under the same locks.
        let market = self.inbox.lock().unwrap();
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
                    market.ticks.as_ref().is_some_and(|q| !q.is_empty())
                } else {
                    market.quote_ready(r.stream)
                },
            ),
            r.deadline(),
            now,
        )?)
    }
}

// 启动元数据和首个仓位快照使用同一次授权判断。
fn position(leg: &Leg) -> Result<(bool, PositionView)> {
    let engine = &leg.run.engine;
    let driver = engine.driver();
    let book = engine.ledger.lock();
    let direct = matches!(leg.api.permission(&driver)?, TradingPermission::Direct(_));
    let view = if direct {
        (
            Some(leg.api.position(&driver, &book)?),
            Default::default(),
            Default::default(),
        )
    } else {
        driver.strategy_position(&book, &leg.run.key, leg.id())?
    };
    Ok((direct, view))
}

fn enable_market(leg: &Leg) -> Result<()> {
    let mut inbox = leg.inbox.lock().unwrap();
    if inbox.ticks.is_some() {
        return Ok(());
    }
    inbox.ticks = Some(Default::default());
    drop(inbox);
    leg.run
        .require_market_trades(leg.symbol())
        .inspect_err(|_| leg.inbox.lock().unwrap().ticks = None)
}
// 本轮选定的插件版本与算法输出。插件实例和未完成请求由账户登记。
#[derive(Default)]
pub struct Plans {
    plans: Mutex<HashMap<String, Arc<Plan>>>,
    batch: super::Batch,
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
        let plan = self.batch.execution(config, broker, model)?;
        let exercise = plan.exercise;
        self.plans.lock().unwrap().insert(symbol.into(), plan);
        Ok(exercise)
    }
    pub(in crate::runtime) fn start(&self, mut leg: &Leg) -> Result<Algorithm> {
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
        let (direct, setup) = position(leg)?;
        let (mut task, mut initial) = Algorithm::start(
            plan,
            leg.symbol(),
            &serde_json::to_vec(&rules)?,
            leg.tick_size().unwrap_or_default(),
            setup,
        )?;
        if let Some(memory) = self.memory.lock().unwrap().get(leg.symbol()) {
            task.memory = memory.clone();
        }
        task.attach(leg, direct, &mut initial)?;
        leg.inbox.lock().unwrap().queue.push_back(initial);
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
