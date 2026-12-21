//! 试算和正式执行使用同一套目标精度、合约窗口和账本定量。
use super::{db, encode, pb, Account, Error, Result};
use crate::runtime::execution::normalize;
use axile_accounting::{conclusion, engine, sizing::Sizing};
use rust_decimal::{prelude::ToPrimitive, Decimal};
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashSet};

fn sizing_row(symbol: &str, size: Sizing, conversion: Value) -> Value {
    let (equity, raw, target, current, step, unit, value, minimum, reason) = size.values;
    json!({"symbol":symbol,"sizing_mode":size.mode,"account_weight":size.weight,"equity":equity,
        "reference_price":size.price,"unit_multiplier":size.multiplier,"unit_notional":unit,
        "target_notional":value,"raw_quantity":raw,"target_quantity":target,"current_quantity":current,
        "quantity_step":step,"min_quantity":size.minimum,"min_notional":minimum,"reason_code":reason,
        "status":if target.is_some() {"SIZED"}else{"UNAVAILABLE"},"value_conversion":if target.is_some() {conversion}else{Value::Null}})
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
        if !ready && !request.trial {
            return Err(Error::unavailable("账户账本尚未就绪"));
        }
        let deadline = self.clock.monotonic() + 30.;
        let (long, short) = self.leverages(&config);
        let (long, short) = (
            request.long_leverage.unwrap_or(long),
            request.short_leverage.unwrap_or(short),
        );
        let parameters = json!({"long_leverage":long,"short_leverage":short,"weight_precision":config["weight_precision"],
            "capture_output":request.capture_output,"trial":request.trial,"preview":plan,"ready":ready,"deadline":deadline});
        let calculate = || self.sdk.preview(&code, &parameters);
        let raw = if ready {
            self.query(calculate)?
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
            reference_quotes_json: encode(&raw["reference_quotes"]),
            validation_error_json: invalid.then(|| encode(&raw["error"])),
        };
        let mut reply = pb::RebalancePlan {
            portfolio: Some(portfolio),
            ..Default::default()
        };
        if !plan || invalid {
            return Ok(reply);
        }
        if !ready {
            reply.planning_error = "请连接账户后预览调仓".into();
            return Ok(reply);
        }
        let weights = normalize(
            &raw,
            long,
            short,
            config["weight_precision"].as_f64().unwrap(),
        );
        let mut facts = json!({"curr_target":weights,"last_target":{},"portfolio_closed_symbols":raw["closed_symbols"],
            "target_mode":raw["mode"],"forbidden_symbols":config["forbidden_symbols"],"risk_symbols":config["risk_symbols"],
            "product_algorithms":{},"trade_rules":config["trade_rules"]});
        match self.query(|| self.preview_rows(&mut facts)) {
            Ok(_) if self.clock.monotonic() >= deadline => {
                reply.planning_error = "组合计算超时".into()
            }
            Ok(rows) => reply.rows_json = encode(&rows),
            Err(error) => reply.planning_error = error.message,
        }
        Ok(reply)
    }

    fn preview_rows(&self, facts: &mut Value) -> Result<Value> {
        self.sdk.resolve_symbols(facts, None)?;
        let held = self.ledger.read(|book| book.held_symbols())?;
        let values: Vec<_> = facts["curr_target"]
            .as_object()
            .unwrap()
            .iter()
            .map(|(s, w)| (s.clone(), w.as_f64().unwrap()))
            .collect();
        let symbols = |field: &str| -> HashSet<String> {
            facts[field]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        };
        let mut closed = symbols("portfolio_closed_symbols");
        let futures = self.descriptor()["session"] == "cn_futures";
        let mut others: BTreeSet<_> = held
            .iter()
            .chain(values.iter().map(|(s, _)| s))
            .chain(&closed)
            .cloned()
            .collect();
        let plan = engine::Targets::from((
            values,
            vec![],
            HashSet::new(),
            symbols("forbidden_symbols"),
            symbols("risk_symbols"),
            futures,
        ));
        let candidates = plan.candidates(&held, |_| true);
        if futures {
            let now = self.clock.shanghai();
            let symbols: Vec<_> = candidates
                .iter()
                .map(|c| c.0.clone())
                .filter(|s| !closed.contains(s))
                .collect();
            let allowed =
                crate::runtime::execution::planning::deadlines(self.market(now, false)?.window(now), symbols.clone())
                    .map_err(Error::invalid)?;
            closed.extend(symbols.into_iter().filter(|s| !allowed.contains_key(s)));
        }
        let prices: Vec<_> = candidates
            .iter()
            .filter(|c| !closed.contains(&c.0))
            .map(|c| (c.0.as_str(), c.1))
            .collect();
        let assets = self.ledger.assets(None, None)?;
        let (inputs, mut decisions) = self.sdk.sizing_inputs(assets, &prices, facts)?;
        self.ledger.read(|book| -> Result<()> {
            let planning = book.planning(inputs.iter().map(|(s, ..)| s.as_str()));
            for (symbol, weight, spec, conversion) in &inputs {
                let size = planning.preview(symbol, *weight, spec)?;
                decisions.insert(symbol.clone(), sizing_row(symbol, size, conversion.clone()));
            }
            Ok(())
        })?;
        if held != self.ledger.read(|book| book.held_symbols())? {
            return Err(Error::invalid("预览期间持仓品种发生变化，请重新预览"));
        }
        let mut rows = Vec::new();
        for (symbol, ..) in candidates {
            others.remove(&symbol);
            let mut row = if closed.contains(&symbol) {
                json!({"symbol":symbol,"reason_code":conclusion::CLOSED,"error":"休市，保留原仓"})
            } else {
                decisions
                    .remove(&symbol)
                    .ok_or_else(|| Error::invalid("定量结果缺失"))?
            };
            delta(&mut row, self.descriptor()["session"] == "cn_stock");
            rows.push(row);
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
