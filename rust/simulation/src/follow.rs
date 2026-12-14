use super::*;
impl Request {
    fn rebalance(&mut self, targets: Map<f64>) -> Result<()> {
        let mut desired = Map::new();
        for (symbol, target) in targets {
            let (name, side) = split_key(&symbol, target, self.hedge)?;
            if target == 0. {
                continue;
            }
            let c = self
                .contracts
                .get(name)
                .ok_or_else(|| format!("{name} 缺少合约资料"))?;
            let key = leg_key(name, side);
            if !aligned(target.abs(), c.step) {
                return Err(format!("{key} 目标不符合数量步长 {}", c.step));
            }
            desired.insert(key, (name.to_owned(), side, target.abs()));
        }
        let keys: Vec<_> = self.state.legs.keys().cloned().collect();
        for key in keys {
            let leg = &self.state.legs[&key];
            let reduction = leg.qty - desired.get(&key).map_or(0., |v| v.2);
            if reduction > self.contracts[&leg.symbol].step * 0.5 {
                self.execute(&key, reduction, false, false);
            }
        }
        self.liquidate();
        if self.report.liquidated {
            return Ok(());
        }
        for (key, (symbol, sign, qty)) in desired {
            let c = &self.contracts[&symbol];
            if c.closed
                || self.state.delivered.contains(&symbol)
                || (!self.hedge && self.state.legs.contains_key(&leg_key(&symbol, -sign)))
            {
                self.report
                    .issues
                    .push(format!("{key} 合约已关闭或反向仓位未平完"));
                continue;
            }
            let leg = self.state.legs.entry(key.clone()).or_insert_with(|| Leg {
                symbol,
                sign,
                qty: 0.,
                basis: c.mark,
                mark: c.mark,
                today: 0.,
                isolated: c.isolated.then_some(0.),
                pending: false,
                time: c.time,
                day: c.day.clone(),
            });
            let add = qty - leg.qty;
            if add > c.step * 0.5 {
                self.execute(&key, add, true, false);
            }
            if self.state.legs.get(&key).is_some_and(|leg| leg.qty == 0.) {
                self.state.legs.remove(&key);
            }
        }
        Ok(())
    }

    pub fn run(mut self) -> Result<Value> {
        for leg in self.state.legs.values_mut().filter(|l| l.time == 0) {
            let c = self
                .contracts
                .get(&leg.symbol)
                .ok_or_else(|| format!("缺少 {} 行情", leg.symbol))?;
            leg.time = c.time;
            leg.day.clone_from(&c.day);
            if c.isolated && leg.isolated.is_none() {
                leg.isolated = Some(c.margin(leg.sign, leg.qty, leg.basis));
            }
        }
        self.validate()?;
        self.advance();
        if let Some(targets) = self.targets.take() {
            if !self.report.liquidated {
                self.rebalance(targets)?;
            }
        }
        let risk = self.risk();
        let equity = self.state.wallet + risk.unrealized;
        if ![equity, risk.available, risk.margin, risk.maintenance]
            .iter()
            .all(|v| v.is_finite())
        {
            return Err("合约模拟金额超出范围".into());
        }
        if self.report.liquidated
            && risk.cross_equity < 0.
            && self.state.legs.values().all(|l| l.isolated.is_some())
        {
            self.report.shortfall -= risk.cross_equity;
        }
        let pending = self.state.legs.values().any(|l| l.pending);
        let status = if pending {
            "liquidating"
        } else if self.report.liquidated {
            "liquidated"
        } else if self.report.issues.is_empty() {
            "settled"
        } else if self.report.fills.is_empty() {
            "rejected"
        } else {
            "partial"
        };
        self.summary(risk, equity, status)
    }

    fn summary(&self, risk: Risk, equity: f64, status: &str) -> Result<Value> {
        let mut positions = Map::new();
        let mut details = Map::new();
        for (key, leg) in &self.state.legs {
            let c = &self.contracts[&leg.symbol];
            let value = leg.qty * leg.mark * c.unit;
            let pnl = leg.pnl(c, leg.mark);
            let maintenance = c.maintenance(leg);
            let margin = leg
                .isolated
                .unwrap_or_else(|| c.margin(leg.sign, leg.qty, leg.mark));
            details.insert(key.clone(), json!({
                "notional": value, "margin": margin, "maintenance": maintenance, "unrealized": pnl
            }));
            if self.hedge {
                positions.insert(key.clone(), leg.qty);
            } else {
                positions.insert(leg.symbol.clone(), leg.qty * leg.sign as f64);
            }
        }
        Ok(
            json!({"state":self.state,"legs":details,"positions":positions,"status":status,"report":self.report,
            "equity":equity,"cash":risk.available,"margin":risk.margin,"maintenance":risk.maintenance,
            "unrealized":risk.unrealized,"cross_equity":risk.cross_equity,"cross_maintenance":risk.cross_maintenance}),
        )
    }
}

fn split_key(symbol: &str, target: f64, hedge: bool) -> Result<(&str, i8)> {
    if hedge {
        if target >= 0. {
            if let Some(s) = symbol.strip_suffix(":LONG") {
                return Ok((s, 1));
            }
            if let Some(s) = symbol.strip_suffix(":SHORT") {
                return Ok((s, -1));
            }
        }
        return Err(format!(
            "{symbol} 双向目标须使用 :LONG 或 :SHORT 后缀和非负数量"
        ));
    }
    Ok((symbol, if target < 0. { -1 } else { 1 }))
}

#[cfg(test)]
mod tests {
    use super::*;

    // 两次估值同一时间段，重复扣款会直接错报权益并可能触发强平。
    #[test]
    fn funding_is_applied_once_after_snapshot_restore() {
        let mut input = json!({
            "hedge": false, "state": {"wallet": 100, "legs": {"A:LONG": {
                "symbol": "A", "qty": 2, "sign": 1, "basis": 100, "mark": 100, "time": 1
            }}},
            "contracts": {"A": {
                "time": 3, "mark": 101, "book": {}, "unit": 1, "step": 1,
                "long_ratio": 0.1, "short_ratio": 0.1,
                "open_ratio": 0, "close_ratio": 0, "close_today_ratio": 0,
                "events": [{"time": 2, "mark": 100, "funding": 0.01}]
            }}
        });
        let first = serde_json::from_value::<Request>(input.clone())
            .unwrap()
            .run()
            .unwrap();
        input["state"] = first["state"].clone();
        let second = serde_json::from_value::<Request>(input)
            .unwrap()
            .run()
            .unwrap();
        assert_eq!(first["equity"], 100.);
        assert_eq!(second["equity"], first["equity"]);
        assert_eq!(second["report"]["funding"], 0.);
    }
}
