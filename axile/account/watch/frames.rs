use super::Rows;
use crate::runtime::{db, pb, Account, Result, Topic};
use serde_json::from_value;
use serde_json::{json, Value};
use std::{collections::HashSet, sync::atomic::Ordering};

type Frame = (pb::AccountUpdate, u64, Option<i64>);

impl Account {
    pub(crate) fn execution_frame(&self) -> pb::Progress {
        self.execution
            .lock()
            .unwrap()
            .as_ref()
            .map(|e| e.progress.clone())
            .unwrap_or_default()
    }

    pub(super) fn frame(&self, request: pb::WatchRequest, rows: &mut Rows) -> Result<Frame> {
        let topic = request.topic();
        let mut frame = pb::AccountUpdate {
            account_id: self.account_id,
            instance_id: self.instance.clone(),
            ..Default::default()
        };
        if matches!(
            topic,
            Topic::Connection | Topic::Orders | Topic::Assets | Topic::Activity | Topic::Estimate
        ) {
            frame.generation = self.generation.load(Ordering::Acquire);
        }
        if !request.position_deltas || rows.generation != Some(frame.generation) {
            *rows = Rows::default();
        }
        rows.generation = Some(frame.generation);
        rows.indices = None;
        rows.reset = false;
        let mut expires = None;
        let mut sequence = 0;
        let args = || json!({"account_id":self.account_id});
        match topic {
            Topic::ConditionalSummary | Topic::ConditionalDetail => {
                self.conditional_view(&mut frame, topic == Topic::ConditionalDetail)?;
                // 仅有读者时刷新展示价与时效告警，交易工作线程不参与采样。
                if self.conditional.has_active() {
                    expires = Some(self.clock.time_us() + 250_000);
                }
                if topic == Topic::ConditionalDetail && self.ready()? {
                    let ledger = self.ledger.lock();
                    for row in &mut frame.conditional_groups {
                        if let Ok((_, l, s, fl, fs)) = ledger.position_quantities(&row.symbol) {
                            row.available = Some(if row.long { fl } else { fs });
                            row.held = Some(if row.long { l } else { s });
                        }
                    }
                }
            }
            Topic::Connection => {
                let mut connection = self.connection_frame()?;
                connection.sampled_at_ms = 0;
                if let Some(market) = &mut connection.market {
                    market.sampled_at_ms = 0;
                }
                sequence = std::mem::take(&mut connection.sequence);
                frame.connection = Some(connection);
            }
            Topic::Execution => {
                frame.execution = Some(self.execution_frame());
            }
            Topic::Estimate => {
                let (value, until) = self.estimate(rows)?;
                expires = until.map(|end| (end * 1e6).round() as i64 + 1000);
                let estimate = if value.is_some() && self.ready()? {
                    value
                } else {
                    None
                };
                frame.equity = Some(pb::Equity {
                    sampled_at_ms: 0,
                    estimate,
                });
            }
            Topic::Assets | Topic::Activity | Topic::Orders if !self.ready()? => (),
            Topic::Assets => {
                frame.assets = if request.position_deltas {
                    rows.assets(&self.ledger).ok()
                } else {
                    self.ledger.assets_snapshot().ok()
                };
            }
            Topic::Orders => frame.current_orders = Some(self.current_orders()?),
            Topic::Activity => {
                let limit = match request.activity_limit {
                    0 => 100,
                    n => n as usize,
                };
                frame.activity = Some(self.activity(&request.activity_symbol, limit)?);
            }
            Topic::Basic => frame.basic = Some(self.basic()),
            Topic::Schedule => frame.schedule = Some(self.schedule_frame()),
            Topic::Observation => {
                let mut snapshot = db::asset_snapshot_latest(
                    &self.path,
                    &json!({"account_id":self.account_id,"include_unit_values":false,"follow_only":false}),
                )?;
                if !snapshot.is_null() {
                    let mut assets = snapshot["assets"].take();
                    self.summary_positions(&mut assets);
                    assets["id"] = snapshot["id"].take();
                    assets["created_at"] = snapshot["created_at"].take();
                    snapshot = assets;
                }
                frame.observation = from_value(snapshot)?;
            }
            Topic::Performance => {
                frame.performance = from_value(db::account_returns(
                    &self.path,
                    &json!({"account_id":self.account_id,"follow":self.plugin.manifest["signal"] == true}),
                )?)?;
            }
            Topic::Result => frame.result = from_value(db::last_execution(&self.path, &args())?)?,
            Topic::Target => frame.target = from_value(self.target()?)?,
            Topic::Recording => frame.recording = Some(self.replay_status()),
            Topic::Repair => {
                frame.repair = Some(
                    self.repair
                        .lock()
                        .unwrap()
                        .progress
                        .clone()
                        .unwrap_or_default(),
                )
            }
            Topic::Journal => {
                frame.journal_event_id = db::latest_execution_event(&self.path, &args())?
                    .as_i64()
                    .unwrap_or_default()
            }
            Topic::Flows => {
                frame.flow_updated_at_us = db::latest_cash_flow_change(&self.path, &args())?
                    .as_i64()
                    .unwrap_or_default()
            }
            Topic::Unspecified => unreachable!(),
        }
        Ok((frame, sequence, expires))
    }

    fn basic(&self) -> pb::AccountBasic {
        let data = self.config.lock().unwrap();
        let currency = if self.plugin.manifest["signal"] == true {
            &data["account_config"]["manual_assets"]["currency"]
        } else {
            &self.plugin.descriptor()["currency"]
        };
        pb::AccountBasic {
            decision_mode: data["decision"]["mode"]
                .as_str()
                .unwrap_or("portfolio")
                .into(),
            name: data["name"].as_str().unwrap_or_default().into(),
            remark: data["remark"].as_str().map(String::from),
            broker_type: self.plugin.id().to_owned(),
            market: data["market"].as_str().unwrap_or_default().into(),
            currency: currency.as_str().unwrap_or_default().into(),
            long_leverage: data["long_leverage"].as_f64(),
            short_leverage: data["short_leverage"].as_f64(),
            portfolio_id: data["portfolio_id"].as_i64(),
            updated_at: data["updated_at"].as_str().unwrap_or_default().into(),
            forbidden_symbols: data["forbidden_symbols"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect(),
        }
    }

    fn summary_positions(&self, assets: &mut Value) {
        // 调仓信号的离线持仓来自这份观测。保留已知可用量，缺失值仍为未知。
        let signal = self.plugin.manifest["signal"] == true;
        for position in assets
            .get_mut("positions")
            .and_then(Value::as_array_mut)
            .into_iter()
            .flatten()
        {
            let net = position["extra"]["net_position"].clone();
            position.as_object_mut().unwrap().retain(|k, _| {
                matches!(
                    k.as_str(),
                    "symbol" | "direction" | "volume" | "market_value"
                ) || (signal && k == "available_volume")
            });
            if !net.is_null() {
                position["net_position"] = net;
            }
        }
    }

    fn project(&self, portfolio: &Value, snapshot: &Value) -> Result<Value> {
        Ok(db::account_target_view(
            &self.path,
            &json!({"account_id":self.account_id,"broker_type":self.plugin.id(),
            "portfolio_id":portfolio,"snapshot_id":snapshot["id"]}),
        )?)
    }

    fn target(&self) -> Result<Value> {
        let portfolio = self.config.lock().unwrap()["portfolio_id"].clone();
        let (snapshot, mut target) = db::latest_account_target(
            &self.path,
            &json!({"account_id":self.account_id,"portfolio_id":portfolio,"broker_type":self.plugin.id()}),
        )?;
        target["portfolio_id"] = portfolio.clone();
        if snapshot.is_null() {
            return Ok(target);
        }
        let quotes = &snapshot["reference_quotes"];
        if self.plugin.manifest["manual_quantities"] == true
            && target["source"] == "manual"
            && target["target_mode"] == "quantity"
        {
            target["strategy_quantity"] = json!(true);
            target["quantities"] = snapshot["normalized_weights"].clone();
        }
        target["reference_quote_times"] = quotes
            .as_object()
            .into_iter()
            .flatten()
            .map(|(symbol, quote)| (symbol.clone(), quote["update_time"].clone()))
            .collect();
        if snapshot["normalized_weights"] == json!({})
            && snapshot["portfolio_closed_symbols"]
                .as_array()
                .is_some_and(|r| !r.is_empty())
        {
            target["previous"] = self.previous_target(&portfolio, &snapshot)?;
        }
        Ok(target)
    }

    fn previous_target(&self, portfolio: &Value, snapshot: &Value) -> Result<Value> {
        let closed = snapshot["portfolio_closed_symbols"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect::<HashSet<_>>();
        let mut before = snapshot["id"].clone();
        loop {
            let rows = db::target_operation(
                &self.path,
                &json!({"op":"previous_account","account_id":self.account_id,
                "portfolio_id":portfolio,"id":before,"target_mode":snapshot["target_mode"]}),
            )?;
            let Some(rows) = rows.as_array().filter(|r| !r.is_empty()) else {
                return Ok(Value::Null);
            };
            for item in rows {
                if item["portfolio_closed_symbols"]
                    .as_array()
                    .is_some_and(|s| !s.is_empty())
                {
                    continue;
                }
                let projected = self.project(portfolio, item)?;
                if projected["quantities"]
                    .as_object()
                    .is_some_and(|sizes| sizes.keys().all(|s| closed.contains(s.as_str())))
                {
                    return Ok(projected);
                }
            }
            before = rows.last().unwrap()["id"].clone();
        }
    }
}
