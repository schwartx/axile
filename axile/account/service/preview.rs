//! 试算和正式执行使用同一套目标精度、合约窗口和账本定量。
use super::db;
use super::{pb, Account, Error, Result};
use crate::runtime::{
    execution::{normalize, output::sizing_row, planning},
    Broker,
};
use axile_accounting::conclusion;
use axile_accounting::market::MarketSchedule;
use rust_decimal::{prelude::ToPrimitive, Decimal};
use serde_json::{json, Value};
use std::collections::BTreeSet;

fn side_keys(symbol: &str) -> [String; 2] {
    [format!("{symbol}:LONG"), format!("{symbol}:SHORT")]
}

fn delta(row: &mut Value, stock: bool) {
    let current = row["current_quantity"].as_f64();
    let target = row["target_quantity"].as_f64();
    if stock && (current.unwrap_or_default() < 0. || target.unwrap_or_default() < 0.) {
        *row = json!({"symbol":row["symbol"],"current_quantity":current,"error":"股票多头账户不能持有或建立空仓","delta":null});
        return;
    }
    let difference = target
        .and_then(Decimal::from_f64_retain)
        .zip(current.and_then(Decimal::from_f64_retain))
        .and_then(|(target, current)| target.checked_sub(current)?.to_f64());
    row["delta"] = json!(difference);
}

impl Account {
    pub(super) fn preview(
        &self,
        request: pb::PortfolioRequest,
        plan: bool,
    ) -> Result<pb::RebalancePlan> {
        self.current()?;
        self.require_portfolio()?;
        let config = self.config.lock().unwrap().clone();
        let code = if let Some(source) = &request.draft_source {
            source.clone()
        } else {
            let portfolio = if plan && request.portfolio_id == 0 {
                config["portfolio_id"]
                    .as_i64()
                    .ok_or_else(|| Error::invalid("账户未绑定组合"))?
            } else {
                request.portfolio_id
            };
            let data =
                db::portfolio_query(&self.path, &json!({"op":"get","portfolio_id":portfolio}))?;
            data["custom_calc_py_code"]
                .as_str()
                .ok_or_else(|| Error::missing("组合不存在"))?
                .to_string()
        };
        let ready = self.ready()?;
        if !ready && (!request.trial || !self.plugin.manifest["market_fields"].is_array()) {
            return Err(Error::unavailable("账户账本尚未就绪"));
        }
        let deadline = self.clock.monotonic() + 30.;
        let (long, short) = self.leverages(&config);
        let (long, short) = (
            request.long_leverage.unwrap_or(long),
            request.short_leverage.unwrap_or(short),
        );
        let reference_mode = self
            .plugin
            .reference_quotes()
            .then_some(if request.trial || plan {
                "on_request"
            } else {
                "default"
            });
        let mut parameters = json!({"long_leverage":long,"short_leverage":short,"weight_precision":config["weight_precision"],
            "capture_output":request.capture_output,"trial":request.trial,"reference_mode":reference_mode,"preview":plan,"ready":ready,"deadline":deadline});
        if plan && request.trial && request.capture_output && request.draft_source.is_some() {
            parameters["trial_cache_prefix"] = json!(request.trial_cache_prefix);
        }
        let calculate = || (self.strategy.portfolio)(self, &code, None, &parameters);
        let raw = if ready {
            self.with_query(|_| calculate())?
        } else {
            calculate()?
        };
        let invalid = !raw["error"].is_null();
        let portfolio = pb::Portfolio {
            mode: raw["mode"].as_str().unwrap_or_default().to_owned(),
            targets: raw
                .get("targets")
                .cloned()
                .map(serde_json::from_value)
                .transpose()?
                .unwrap_or_default(),
            closed_symbols: raw
                .get("closed_symbols")
                .cloned()
                .map(serde_json::from_value)
                .transpose()?
                .unwrap_or_default(),
            output: raw
                .get("output")
                .cloned()
                .map(serde_json::from_value)
                .transpose()?
                .unwrap_or_default(),
            reference_quotes: serde_json::from_value::<Option<_>>(raw["reference_quotes"].clone())?
                .unwrap_or_default(),
            validation_error: invalid.then(|| raw["error"].clone().into()),
            ..Default::default()
        };
        let mut reply = pb::RebalancePlan {
            portfolio: Some(portfolio),
            ..Default::default()
        };
        if invalid {
            return Ok(reply);
        }
        if plan && !ready {
            reply.planning_error = if self.plugin.manifest["signal"] == true {
                "模拟资产尚未同步，暂时无法预览调仓"
            } else {
                "请连接账户后预览调仓"
            }
            .into();
            return Ok(reply);
        }
        let hedge = self.signal_hedge(&config);
        let weights = match normalize(
            &raw,
            long,
            short,
            config["weight_precision"]
                .as_f64()
                .ok_or_else(|| Error::invalid("缺少账户权重精度"))?,
            self.uses_catalog(),
            hedge,
        ) {
            Ok(weights) => weights,
            Err(error) if !plan => return Err(error),
            Err(error) => {
                reply.planning_error = error.message;
                return Ok(reply);
            }
        };
        if !plan {
            let portfolio = reply.portfolio.as_mut().unwrap();
            portfolio.normalized_targets = serde_json::from_value(weights)?;
            portfolio.sizing_config = Some(db::sizing_config(&config, long, short).into());
            return Ok(reply);
        }
        if request.trial {
            reply.symbol_controls = Some(pb::SymbolControls {
                forbidden_symbols: serde_json::from_value::<Option<_>>(
                    config["forbidden_symbols"].clone(),
                )?
                .unwrap_or_default(),
                risk_symbols: serde_json::from_value::<Option<_>>(config["risk_symbols"].clone())?
                    .unwrap_or_default(),
            });
        }
        let selection = self.select_algorithm(&config)?;
        let facts = json!({"strategy_target":raw["targets"],"weight_precision":config["weight_precision"],
            "signal_hedge":hedge,"curr_target":weights,"last_target":{},"portfolio_closed_symbols":raw["closed_symbols"],
            "target_mode":raw["mode"],"forbidden_symbols":config["forbidden_symbols"],"risk_symbols":config["risk_symbols"],
            "algorithm":selection["algorithm"],"product_algorithms":selection["product_algorithms"],"trade_rules":config["trade_rules"]});
        match self.with_query(|broker| self.preview_rows(broker, &facts)) {
            Ok(_) if self.clock.monotonic() >= deadline => {
                reply.planning_error = "组合计算超时".into()
            }
            Ok(rows) => reply.rows = serde_json::from_value(rows)?,
            Err(error) => reply.planning_error = error.message,
        }
        Ok(reply)
    }

    fn preview_rows(&self, broker: &Broker, facts: &Value) -> Result<Value> {
        let held = self.ledger.read(|book| book.held_symbols())?;
        let closed = planning::codes(facts, "portfolio_closed_symbols");
        let futures = self.market_schedule == MarketSchedule::CnFutures;
        let plan = planning::targets(facts, self.uses_catalog(), closed.clone())?;
        let mut others: BTreeSet<_> = held
            .iter()
            .chain(plan.symbols())
            .chain(&closed)
            .cloned()
            .collect();
        let mut candidates = plan.candidates(&held, |_| true);
        if futures {
            let now = self.clock.shanghai();
            planning::apply_session(&self.market(now, false), now, &mut candidates)?;
        }
        let prices: Vec<_> = planning::tradable(&candidates).collect();
        let (assets, _) = self.ledger.assets(None, None)?;
        let (inputs, mut decisions) = broker.plan_prices(&assets, &prices, facts)?;
        self.ledger.read(|book| -> Result<()> {
            let planning = book.planning(inputs.iter().map(|(s, ..)| s.as_str()));
            for (symbol, weight, spec, conversion) in &inputs {
                if let Some(weights) = plan.sides(symbol) {
                    let sizes = planning.preview_sides(symbol, weights, spec)?;
                    for (key, size) in side_keys(symbol).into_iter().zip(sizes) {
                        decisions.insert(
                            key.clone(),
                            sizing_row(&key, &size, conversion.as_deref(), self.plugin.id()),
                        );
                    }
                    continue;
                }
                let size = planning.preview(symbol, *weight, spec)?;
                decisions.insert(
                    symbol.clone(),
                    sizing_row(symbol, &size, conversion.as_deref(), self.plugin.id()),
                );
            }
            Ok(())
        })?;
        if held != self.ledger.read(|book| book.held_symbols())? {
            return Err(Error::invalid("预览期间持仓品种发生变化，请重新预览"));
        }
        let mut rows = Vec::new();
        for (symbol, _, _, paused) in candidates {
            others.remove(&symbol);
            let keys = if plan.sides(&symbol).is_some() {
                side_keys(&symbol).to_vec()
            } else {
                vec![symbol.clone()]
            };
            let error = if paused {
                Some(json!({"reason_code":conclusion::CLOSED,"error":"休市，保留原仓"}))
            } else {
                decisions.remove(&symbol)
            };
            for symbol in keys {
                let mut row = decisions
                    .remove(&symbol)
                    .or_else(|| error.clone())
                    .ok_or_else(|| Error::invalid("定量结果缺失"))?;
                row["symbol"] = json!(symbol);
                if row["sizing_mode"].is_string() {
                    db::sizing_weights(
                        &mut row,
                        facts["strategy_target"].get(&symbol),
                        facts["curr_target"].get(&symbol),
                        &facts["weight_precision"],
                    );
                }
                delta(&mut row, self.market_schedule == MarketSchedule::CnStock);
                rows.push(row);
            }
        }
        for symbol in others {
            let reason = if closed.contains(&symbol) {
                "休市，保留原仓"
            } else {
                "禁止交易，保留原仓"
            };
            rows.push(json!({"symbol":symbol,"error":reason,"delta":null}));
        }
        Ok(Value::Array(rows))
    }
}
