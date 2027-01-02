//! 保护组只给本次执行腿授权。算法、行情、额度调度和交易命令与组合执行共用。
use super::{driver::Run, native::Plans, planning::Inputs, pricing, Control};
use crate::runtime::conditional::ExitIntent;
use crate::runtime::{broker::BrokerState, Account, Error, Result};
use axile_accounting::{
    engine::{Deadlines, ExecutionMode},
    market::MarketSchedule,
};
use serde_json::Value;
use std::sync::Arc;

pub(in crate::runtime) fn prepare(
    a: &Account,
    algorithms: &Plans,
    symbol: &str,
    config: &Value,
    model: &str,
) -> Result<String> {
    let name = config["method"]
        .as_str()
        .filter(|m| !m.trim().is_empty())
        .ok_or_else(|| Error::invalid("缺少退出算法名称"))?;
    if config.get("params").is_some_and(|p| !p.is_object())
        || algorithms.prepare(symbol, config, a.plugin.id(), model)?
    {
        return Err(Error::invalid("减仓需要有效的普通执行算法"));
    }
    Ok(name.into())
}

pub(in crate::runtime) struct Exit {
    pub intent_id: String,
    pub symbol: String,
    pub generation: u64,
    pub model: String,
    pub terms: pricing::OrderTerms,
    pub today_first: Option<bool>,
    pub lots: axile_accounting::engine::OrderLots,
    pub day: String,
}

impl Exit {
    pub(super) fn check(&self, a: &Account) -> Result<()> {
        a.require_active()?;
        a.check_protection_generation(self.generation)?;
        if a.execution_frame().execution_id.is_some()
            || !a.ready()?
            || self.day != a.ledger.lock().current_trading_day()
        {
            return Err(Error::unavailable("退出授权已失效，等待账户重新核对"));
        }
        Ok(())
    }
}

impl Account {
    pub(in crate::runtime) fn execute_intent(
        &self,
        intent: &ExitIntent,
        generation: u64,
        state: &BrokerState,
    ) -> Result<()> {
        let symbol = &intent.symbol;
        let row = self
            .broker()?
            .specs(std::slice::from_ref(symbol))?
            .remove(symbol);
        let contracts = pricing::Contracts::load(self, std::iter::once(symbol.as_str()))?;
        let lots = contracts
            .exit(symbol, row.as_ref(), Some(intent.tick))?
            .lots;
        let cap = self.order_cap(symbol)?;
        let policy = pricing::close_policy(&self.config.lock().unwrap())?;
        let terms = pricing::OrderTerms {
            tick: Some(intent.tick),
            instrument: row,
            cap,
            conversion: None,
        };
        let mut rules = contracts.order_rules(symbol, &state.parameter_model, &terms, &policy)?;
        if !rules.offset {
            for lot in rules.lots.get_or_insert([lots; 2]) {
                *lot = lot.capped(cap);
            }
        }
        rules.step = Some(lots.step);
        rules.min_quantity = lots.minimum;
        let today_first = rules
            .close
            .as_ref()
            .filter(|p| p.split)
            .and_then(|p| p.today_first);
        let (request, day) = self.exit_request(intent, today_first, lots.capped(cap))?;
        let exit = Exit {
            intent_id: intent.id.clone(),
            symbol: symbol.clone(),
            generation,
            terms,
            model: state.parameter_model.clone(),
            today_first,
            lots,
            day,
        };
        let at = self.clock.shanghai();
        let market = self.market(at, false);
        let inputs = Inputs {
            trigger: "conditional".into(),
            account_id: self.account_id,
            quantity: true,
            algorithm: intent.algorithm.clone(),
            product_algorithms: Value::Null,
            // 组合的品种报价偏好不能覆盖退出条件指定的算法价格。限量仍由引擎和临发复核约束。
            trade_rules: Value::Null,
            futures_close_policy: policy,
            stock_session: (self.market_schedule == MarketSchedule::CnStock)
                .then_some((market.phase, market.day)),
            deadlines: Arc::new(Deadlines {
                known: Default::default(),
                market,
                at,
            }),
        };
        exit.check(self)?;
        let run = Run::start(
            self,
            &intent.group_id,
            Arc::new(Control::new(self.clock.clone())),
            ExecutionMode::Reduction(request, Box::new(rules)),
            inputs,
            Some(exit),
        )?;
        Run::execute(&run, self)
    }
}
