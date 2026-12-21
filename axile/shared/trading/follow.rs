use super::*;
#[derive(Serialize)]
#[cfg_attr(feature = "python", derive(pyo3::IntoPyObjectRef))]
struct Detail {
    notional: f64,
    margin: f64,
    maintenance: f64,
    unrealized: f64,
}

#[derive(Serialize)]
#[cfg_attr(feature = "python", derive(pyo3::IntoPyObjectRef))]
pub struct Summary {
    state: State,
    legs: Map<Detail>,
    positions: Map<f64>,
    status: &'static str,
    report: Report,
    equity: f64,
    cash: f64,
    margin: f64,
    maintenance: f64,
    unrealized: f64,
    cross_equity: f64,
    cross_maintenance: f64,
}

#[cfg(feature = "python")]
impl Summary {
    pub(crate) fn resume(self, contracts: Contracts, hedge: bool) -> Request {
        Request {
            state: self.state,
            contracts,
            hedge,
            report: self.report,
            targets: None,
        }
    }
}

impl Request {
    fn rebalance(&mut self, targets: Map<f64>) -> Result<Option<Risk>> {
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
        let mut index = 0;
        while index < self.state.ledger.legs.len() {
            let leg = &self.state.ledger.legs[index];
            let reduction = leg.position.qty - desired.get(&leg.data.key).map_or(0., |v| v.2);
            if reduction > self.contracts[&leg.symbol].step * 0.5 {
                let before = self.state.ledger.legs.len();
                self.execute(index, reduction, false, false);
                if self.state.ledger.legs.len() < before {
                    continue;
                }
            }
            index += 1;
        }
        // 减仓后已核对过风险，只有后续再开仓才需要重新估值。
        let mut risk = self.liquidate();
        if self.report.liquidated {
            return Ok(risk);
        }
        for (key, (symbol, sign, qty)) in desired {
            let c = &self.contracts[&symbol];
            if c.closed
                || self.state.delivered.contains(&symbol)
                || (!self.hedge && self.state.index(&leg_key(&symbol, -sign)).is_ok())
            {
                self.report
                    .issues
                    .push(format!("{key} 合约已关闭或反向仓位未平完"));
                continue;
            }
            let index = match self.state.index(&key) {
                Ok(i) => i,
                Err(i) => {
                    self.state.ledger.legs.insert(
                        i,
                        Leg {
                            symbol,
                            sign,
                            position: Default::default(),
                            data: Simulation {
                                key,
                                mark: c.mark,
                                isolated: c.isolated.then_some(0.),
                                pending: false,
                                time: c.time,
                                day: c.day.clone(),
                            },
                        },
                    );
                    i
                }
            };
            let add = qty - self.state.ledger.legs[index].position.qty;
            if add > c.step * 0.5 {
                risk = None;
                self.execute(index, add, true, false);
            }
            if self.state.ledger.legs[index].position.qty == 0. {
                self.state.ledger.legs.remove(index);
            }
        }
        Ok(risk)
    }

    pub fn run(self) -> Result<Summary> {
        self.evaluate().map(|(summary, _)| summary)
    }

    #[cfg(feature = "python")]
    pub(crate) fn opening(state: State, contracts: Contracts, hedge: bool) -> Self {
        Self {
            state,
            contracts,
            hedge,
            report: Report::default(),
            targets: None,
        }
    }

    #[cfg(feature = "python")]
    pub(crate) fn settle(mut self, targets: Map<f64>, mut additions: Contracts) -> Result<Summary> {
        for (symbol, contract) in &additions {
            if self.contracts.contains_key(symbol) {
                return Err(format!("{symbol} 不能替换已估值的盘口"));
            }
            contract.validate(symbol)?;
        }
        // 估值已消费原有盘口和历史事件，只对新标的恢复同一时刻用掉的深度。
        Self::apply_consumed(&self.state, &mut additions);
        self.contracts.extend(additions);
        self.targets = Some(targets);
        self.finish(None).map(|(summary, _)| summary)
    }

    pub(crate) fn evaluate(mut self) -> Result<(Summary, Contracts)> {
        for leg in self
            .state
            .ledger
            .legs
            .iter_mut()
            .filter(|l| l.data.time == 0)
        {
            let c = self
                .contracts
                .get(&leg.symbol)
                .ok_or_else(|| format!("缺少 {} 行情", leg.symbol))?;
            leg.data.time = c.time;
            leg.data.day.clone_from(&c.day);
            if c.isolated && leg.data.isolated.is_none() {
                leg.data.isolated = Some(c.margin(leg.sign, leg.position.qty, leg.position.basis));
            }
        }
        self.validate()?;
        let risk = self.advance();
        self.finish(risk)
    }

    fn finish(mut self, mut risk: Option<Risk>) -> Result<(Summary, Contracts)> {
        if let Some(targets) = self.targets.take() {
            if !self.report.liquidated {
                risk = self.rebalance(targets)?;
            }
        }
        let risk = risk.unwrap_or_else(|| self.risk());
        let equity = risk.equity.ok_or("合约模拟金额超出范围")?;
        if ![equity, risk.available, risk.margin, risk.maintenance]
            .iter()
            .all(|v| v.is_finite())
        {
            return Err("合约模拟金额超出范围".into());
        }
        if self.report.liquidated
            && risk.cross_equity < 0.
            && self
                .state
                .ledger
                .legs
                .iter()
                .all(|l| l.data.isolated.is_some())
        {
            self.report.shortfall -= risk.cross_equity;
        }
        let pending = self.state.ledger.legs.iter().any(|l| l.data.pending);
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
        Ok(self.summary(risk, equity, status))
    }

    fn summary(self, risk: Risk, equity: f64, status: &'static str) -> (Summary, Contracts) {
        let mut positions = Map::new();
        let mut details = Map::new();
        for leg in &self.state.ledger.legs {
            let key = &leg.data.key;
            let c = &self.contracts[&leg.symbol];
            let value = notional(leg.position.qty, leg.data.mark, c.unit);
            let pnl = leg_pnl(leg, c);
            let maintenance = c.maintenance(leg);
            let margin = leg
                .data
                .isolated
                .unwrap_or_else(|| c.margin(leg.sign, leg.position.qty, leg.data.mark));
            details.insert(
                key.clone(),
                Detail {
                    notional: value,
                    margin,
                    maintenance,
                    unrealized: pnl,
                },
            );
            if self.hedge {
                positions.insert(key.clone(), leg.position.qty);
            } else {
                positions.insert(leg.symbol.clone(), leg.position.qty * leg.sign as f64);
            }
        }
        let summary = Summary {
            state: self.state,
            legs: details,
            positions,
            status,
            report: self.report,
            equity,
            cash: risk.available,
            margin: risk.margin,
            maintenance: risk.maintenance,
            unrealized: risk.unrealized,
            cross_equity: risk.cross_equity,
            cross_maintenance: risk.cross_maintenance,
        };
        (summary, self.contracts)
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
        let mut input = serde_json::json!({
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
        input["state"] = serde_json::to_value(&first.state).unwrap();
        let second = serde_json::from_value::<Request>(input)
            .unwrap()
            .run()
            .unwrap();
        assert_eq!(first.equity, 100.);
        assert_eq!(second.equity, first.equity);
        assert_eq!(second.report.funding, 0.);
    }
}
