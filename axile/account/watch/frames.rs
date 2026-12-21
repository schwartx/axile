use crate::runtime::{db, encode, pb, Account, Result, Topic};
use prost::Message;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{collections::HashSet, sync::atomic::Ordering};

fn fields(data: &Value) -> Value {
    let mut result = json!({});
    for (name, v) in data.as_object().into_iter().flatten() {
        if matches!(
            name.as_str(),
            "min_volume"
                | "stop_price"
                | "filled_amount"
                | "value"
                | "percent"
                | "target_volume"
                | "target_value"
                | "target_percent"
                | "cum_quote"
                | "activate_price"
                | "price_rate"
                | "error_msg"
                | "ord_rej_reason_detail"
                | "cancel_reason"
                | "status_msg"
                | "exchange_trade_id"
                | "amount"
                | "cost"
                | "realized_pnl"
                | "is_maker"
                | "time_in_force"
                | "reduce_only"
                | "position_side"
                | "price_type"
                | "volume_condition"
                | "time_condition"
                | "position_price"
                | "position_profit"
                | "margin"
                | "open_cost"
                | "position_cost"
                | "frozen"
                | "close_profit"
                | "commission"
                | "open_price"
                | "float_profit"
                | "last_price"
                | "today_volume"
                | "yesterday_volume"
                | "diluted_price"
                | "diluted_profit"
                | "open_profit"
                | "unrealized_pnl"
                | "liquidation_price"
                | "mark_price"
                | "break_even_price"
                | "initial_margin"
                | "maintenance_margin"
                | "isolated_margin"
                | "isolated_wallet"
                | "adl"
                | "margin_asset"
                | "short_frozen"
                | "long_frozen"
                | "available_now"
                | "long_yd"
                | "short_yd"
                | "quote_asset"
        ) && matches!(v, Value::String(_) | Value::Bool(_) | Value::Number(_))
        {
            result[name] = v.clone();
        }
    }
    result
}

// SDK 原始报文不出网。嵌套记录也只能保留表格允许的标量字段。
pub(in crate::runtime) fn display_fields(value: &mut Value) {
    match value {
        Value::Array(items) => items.iter_mut().for_each(display_fields),
        Value::Object(row) => {
            let raw = row.remove("raw");
            row.values_mut().for_each(display_fields);
            if let Some(raw) = raw.and_then(|v| serde_json::from_str::<Value>(v.as_str()?).ok()) {
                let mut kept = fields(&raw);
                if let Some(attributes) = raw.get("position_attributes") {
                    kept["position_attributes"] = fields(attributes);
                }
                if !kept.as_object().unwrap().is_empty() {
                    row.insert("raw".into(), Value::String(kept.to_string()));
                }
            }
        }
        _ => (),
    }
}

type Frame = (pb::AccountUpdate, [u8; 32], Option<i64>);

impl Account {
    pub(super) fn frame(&self, request: pb::WatchRequest) -> Result<Frame> {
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
        let mut expires = None;
        let mut activity = None;
        let mut sequence = 0;
        let args = json!({"account_id":self.account_id});
        match topic {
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
                frame.execution = Some(
                    self.execution
                        .lock()
                        .unwrap()
                        .as_ref()
                        .map(|e| e.progress.clone())
                        .unwrap_or_default(),
                );
            }
            Topic::Estimate => {
                let _guard = self.watch.estimates.lock().unwrap();
                let active = self.ready()?;
                let mut value = self.sdk.estimate(active).unwrap_or_default();
                if let Some(until) = value
                    .as_object_mut()
                    .and_then(|row| row.remove("valid_until"))
                    .and_then(|v| v.as_f64())
                {
                    expires = Some((until * 1e6) as i64 + 1000);
                }
                let estimate_json =
                    (active && !value.is_null() && self.ready()?).then(|| encode(&value));
                frame.equity = Some(pb::Equity {
                    sampled_at_ms: 0,
                    estimate_json,
                });
            }
            Topic::Assets | Topic::Activity | Topic::Orders if !self.ready()? => (),
            Topic::Assets => {
                if let Ok(mut assets) = self.sdk.ledger_assets() {
                    display_fields(&mut assets);
                    self.positions(&mut assets, false)?;
                    frame.assets_json = Some(encode(&assets));
                }
            }
            Topic::Orders => {
                let mut orders = self.current_orders()?;
                display_fields(&mut orders);
                frame.current_orders_json = Some(encode(&orders));
            }
            Topic::Activity => {
                let limit = match request.activity_limit {
                    0 => 100,
                    n => n as usize,
                };
                let mut data = self.activity(&request.activity_symbol, limit)?;
                display_fields(&mut data);
                data.as_object_mut().unwrap().remove("sampled_at");
                frame.activity_json = Some(encode(&data));
                activity = Some(data);
            }
            Topic::Basic => frame.basic = Some(self.basic()),
            Topic::Schedule => frame.schedule = Some(self.schedule_frame()),
            Topic::Observation => {
                let mut snapshot = db::asset_snapshot_latest(
                    &self.path,
                    &json!({"account_id":self.account_id,"include_unit_values":false,"follow_only":false}),
                )?;
                if !snapshot.is_null() {
                    let assets = &mut snapshot["assets"];
                    self.positions(assets, true)?;
                    snapshot = json!({"id":snapshot["id"],"created_at":snapshot["created_at"],"positions":snapshot["assets"]["positions"],
                        "total_asset":snapshot["assets"]["total_asset"],"available_cash":snapshot["assets"]["available_cash"],
                        "currency":snapshot["assets"]["currency"],"positions_known":snapshot["assets"]["positions_known"]});
                }
                frame.observation_json = Some(encode(&snapshot));
            }
            Topic::Performance => {
                let follow = self.broker_type == "rebalance_signal"
                    && self.config.lock().unwrap()["account_config"]["follow_target"] == true;
                frame.performance_json = Some(encode(&db::account_returns(
                    &self.path,
                    &json!({"account_id":self.account_id,"follow":follow}),
                )?));
            }
            Topic::Result => {
                frame.result_json = Some(encode(&db::last_execution(&self.path, &args)?))
            }
            Topic::Target => frame.target_json = Some(encode(&self.target()?)),
            Topic::Recording => frame.recording = Some(self.replay.status()),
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
                frame.journal_event_id = db::latest_execution_event(&self.path, &args)?
                    .as_i64()
                    .unwrap_or_default()
            }
            Topic::Flows => {
                frame.flow_updated_at_us = db::latest_cash_flow_change(&self.path, &args)?
                    .as_i64()
                    .unwrap_or_default()
            }
            Topic::Unspecified => unreachable!(),
        }
        let key = Sha256::digest(frame.encode_to_vec()).into();
        let sampled = self.clock.ms();
        if let Some(data) = &mut frame.connection {
            data.sampled_at_ms = sampled;
            data.sequence = sequence;
            if let Some(market) = &mut data.market {
                market.sampled_at_ms = sampled;
            }
        }
        if let Some(data) = &mut frame.execution {
            data.sampled_at_ms = sampled;
        }
        if let Some(data) = &mut frame.equity {
            data.sampled_at_ms = sampled;
        }
        if let Some(mut data) = activity {
            data["sampled_at"] = json!(self.clock.now());
            frame.activity_json = Some(encode(&data));
        }
        Ok((frame, key, expires))
    }

    fn basic(&self) -> pb::AccountBasic {
        let data = self.config.lock().unwrap();
        let currency = if self.broker_type == "rebalance_signal" {
            &data["account_config"]["manual_assets"]["currency"]
        } else {
            &self.settings["brokers"][&self.broker_type]["currency"]
        };
        pb::AccountBasic {
            name: data["name"].as_str().unwrap_or_default().into(),
            remark: data["remark"].as_str().map(String::from),
            broker_type: self.broker_type.clone(),
            market: data["market"].as_str().unwrap_or_default().into(),
            currency: currency.as_str().unwrap_or_default().into(),
            long_leverage: data["long_leverage"].as_f64(),
            short_leverage: data["short_leverage"].as_f64(),
            portfolio_id: data["portfolio_id"].as_i64(),
            updated_at: data["updated_at"].as_str().unwrap_or_default().into(),
        }
    }

    fn positions(&self, assets: &mut Value, summary: bool) -> Result<()> {
        for position in assets
            .get_mut("positions")
            .and_then(Value::as_array_mut)
            .into_iter()
            .flatten()
        {
            let net = position["extra"]["net_position"].clone();
            if summary {
                position.as_object_mut().unwrap().retain(|k, _| {
                    matches!(
                        k.as_str(),
                        "symbol" | "direction" | "volume" | "market_value"
                    )
                });
            }
            if let Some(symbol) = position["symbol"].as_str() {
                let canonical = self.sdk.canonical(symbol)?;
                if canonical != symbol {
                    position["canonical_symbol"] = json!(canonical);
                }
            }
            if !net.is_null() {
                position["net_position"] = net;
            }
        }
        Ok(())
    }

    fn project(&self, portfolio: &Value, snapshot: &Value) -> Result<Value> {
        Ok(db::target_view(
            &self.path,
            &json!({"account_id":self.account_id,"broker_type":self.broker_type,
            "portfolio_id":portfolio,"snapshot_id":snapshot["id"]}),
            &|_, symbols| {
                symbols
                    .into_iter()
                    .map(|s| {
                        let alias = self.sdk.canonical(&s).map_err(|e| {
                            axile_storage::error::AnalysisError::new("INVALID_REQUEST", e.message)
                        })?;
                        Ok((s, alias))
                    })
                    .collect()
            },
        )?)
    }

    fn target(&self) -> Result<Value> {
        let portfolio = self.config.lock().unwrap()["portfolio_id"].clone();
        let snapshot = if portfolio.is_null() {
            Value::Null
        } else {
            db::target_operation(
                &self.path,
                &json!({"op":"latest_account","account_id":self.account_id,"portfolio_id":portfolio}),
            )?
        };
        let mut target = self.project(&portfolio, &snapshot)?;
        target["portfolio_id"] = portfolio.clone();
        if snapshot.is_null() {
            return Ok(target);
        }
        let quotes = &snapshot["reference_quotes"];
        if self.broker_type == "ctp"
            && target["source"] == "manual"
            && target["target_mode"] == "quantity"
        {
            target["strategy_quantity"] = json!(true);
            target["quantities"] = snapshot["normalized_weights"].clone();
        }
        let mut aliases = json!({});
        for symbol in ["weights", "quantities"]
            .into_iter()
            .flat_map(|k| {
                target[k]
                    .as_object()
                    .into_iter()
                    .flat_map(|m| m.keys().map(String::as_str))
            })
            .chain(
                target["portfolio_closed_symbols"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str),
            )
        {
            let alias = self
                .sdk
                .canonical(quotes[symbol]["symbol"].as_str().unwrap_or(symbol))?;
            if alias != symbol {
                aliases[symbol] = json!(alias);
            }
        }
        let mut times = json!({});
        for quote in quotes.as_object().into_iter().flat_map(|v| v.values()) {
            times[self.sdk.canonical(quote["symbol"].as_str().unwrap())?] =
                quote["update_time"].clone();
        }
        target["symbols"] = aliases;
        target["reference_quote_times"] = times;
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
            .map(|s| self.sdk.canonical(s))
            .collect::<Result<HashSet<_>>>()?;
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
            'next: for item in rows {
                if item["portfolio_closed_symbols"]
                    .as_array()
                    .is_some_and(|s| !s.is_empty())
                {
                    continue;
                }
                let projected = self.project(portfolio, item)?;
                if let Some(sizes) = projected["quantities"].as_object() {
                    for symbol in sizes.keys() {
                        if !closed.contains(&self.sdk.canonical(symbol)?) {
                            continue 'next;
                        }
                    }
                    return Ok(projected);
                }
            }
            before = rows.last().unwrap()["id"].clone();
        }
    }
}
