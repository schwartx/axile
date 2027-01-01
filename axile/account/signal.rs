//! 本地模拟柜台只读写本账户资产，行情与合约规则独立获取。
use super::{broker::public, db, Account, Error, Result};
use crate::broker_registry::{ctp_market_config, resolve, Plugin};
use serde_json::{json, Value};
use std::sync::Arc;

impl Account {
    pub(super) fn signal_lookup(self: &Arc<Self>, op: &str, args: Value) -> Result<Value> {
        if self.plugin.manifest["signal"] != true {
            return Err(Error::invalid("仅模拟账户可访问模拟账本"));
        }
        let id = self.account_id;
        match op {
            "signal_restore" => {
                let stock =
                    self.market_schedule == axile_accounting::market::MarketSchedule::CnStock;
                for follow in [true, false] {
                    let mut row = db::asset_snapshot_latest(
                        &self.path,
                        &json!({"account_id":id,"follow_only":follow,"restore_stock":stock,"restore_contract":!stock}),
                    )?;
                    if !row.is_null() {
                        return Ok(row["assets"].take());
                    }
                }
                return Ok(Value::Null);
            }
            "signal_save" => {
                return Ok(db::asset_snapshot_write(
                    &self.path,
                    &json!({"account_id":id,
                    "created_at":self.clock.now(),"account_assets":args}),
                )?);
            }
            _ => {}
        }
        let (config, market) = {
            let account = self.config.lock().unwrap();
            let config = &account["account_config"];
            let mut input = json!({"quote_source":config["quote_source"],"contract_rules":{"broker_type":config["contract_rules"]["broker_type"]}});
            if op == "signal_parameters" && config["contract_rules"].is_object() {
                let rules = &config["contract_rules"];
                input["contract_rules"]["fee_bps"] = rules["fee_bps"].clone();
                for symbol in args["symbols"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .chain(["*"])
                {
                    for field in ["instruments", "tiers", "overrides"] {
                        if let Some(value) = rules[field].get(symbol) {
                            input["contract_rules"][field][symbol] = value.clone();
                        }
                    }
                }
            }
            (input, account["market"].clone())
        };
        let source = &config["quote_source"];
        if matches!(op, "signal_contracts" | "signal_contract") {
            let plugin = parameter_plugin(&config, &market)?;
            let convert = |input: &Value| {
                public::read(&plugin, &Value::Null, "signal_contract", input).map(|r| r.value)
            };
            if op == "signal_contract" {
                return convert(&args);
            }
            let mut contracts = json!({});
            for input in args
                .as_array()
                .ok_or_else(|| Error::invalid("缺少模拟合约参数"))?
            {
                let symbol = input["symbol"]
                    .as_str()
                    .ok_or_else(|| Error::invalid("缺少模拟合约品种"))?;
                contracts[symbol] = convert(input)?;
            }
            return Ok(contracts);
        }
        let symbols: Vec<String> = serde::Deserialize::deserialize(&args["symbols"])?;
        if op == "signal_securities" {
            use axile_storage::instrument_catalog::securities;
            let mut saved = securities::lookup(&self.path, &symbols)
                .map_err(|e| Error::invalid(e.to_string()))?;
            let missing: Vec<_> = symbols.iter().filter(|s| !saved.contains_key(*s)).collect();
            if !missing.is_empty() && source["kind"] == "gm" {
                let (plugin, market) = signal_market(source)?;
                let response =
                    public::read(&plugin, &market, "securities", &json!({"symbols":missing}))?;
                let rows: Vec<securities::Security> = serde_json::from_value(response.value)?;
                if !rows.is_empty() {
                    securities::save(&self.path, &rows)
                        .map_err(|e| Error::invalid(e.to_string()))?;
                    saved.extend(rows.into_iter().map(|row| (row.symbol.clone(), row)));
                }
            }
            return Ok(json!(saved));
        }
        if op == "signal_parameters" {
            if self.instrument_kind() == "futures" {
                return axile_storage::instrument_catalog::rules::parameters(&self.path, symbols)
                    .map_err(|e| Error::invalid(e.to_string()));
            }
            let plugin = parameter_plugin(&config, &market)?;
            let rules = &config["contract_rules"];
            let request = json!({"symbols": symbols, "instruments":rules["instruments"], "tiers":rules["tiers"], "fee_bps":rules["fee_bps"],"overrides":rules["overrides"]});
            return Ok(public::read(&plugin, &Value::Null, "signal_parameters", &request)?.value);
        }
        if op != "signal_quotes" {
            return Err(Error::invalid("未知的账户资料查询"));
        }
        let kind = source["kind"].as_str().unwrap_or_default();
        if kind == "custom" {
            // 已订阅标的直接复用新鲜推送。持仓事件补查仍须运行用户的历史函数。
            if let Ok(broker) = self.broker() {
                let mut rows = json!({});
                let now = self.clock.time_us() as f64 / 1e6;
                for symbol in &symbols {
                    if let Some(q) = broker.host.quotes.last_event(symbol).filter(|q| {
                        q.freshness_error(now).is_none()
                            && (args["starts"].get(symbol).is_none() || q.follow_events.is_some())
                    }) {
                        rows[symbol] = q.payload();
                    }
                }
                if symbols.iter().all(|s| rows[s].is_object()) {
                    return Ok(rows);
                }
            }
            let hooks = self
                .strategy
                .forms
                .as_ref()
                .ok_or_else(|| Error::unsupported("自定义行情需要 Python 入口"))?;
            return (hooks.custom_quotes)(
                source["code"].as_str().unwrap_or_default(),
                symbols,
                &args["starts"],
            );
        }
        let response = if kind == "broker" {
            let (stream, session) = self
                .simulation_market
                .lock()
                .unwrap()
                .clone()
                .ok_or_else(|| Error::unavailable("模拟行情会话未启动"))?;
            let mut response = stream.request("signal_quotes", &args, Some(&session), None)?;
            public::signal_events(&mut response, &args)?;
            response
        } else {
            let (plugin, market) = signal_market(source)?;
            public::read(
                &plugin,
                &market,
                "subscribe",
                &json!({"symbols":symbols,"timeout":5.0,"contracts":{}}),
            )?
        };
        let mut rows = json!({});
        for q in response.quotes {
            let symbol = &q.row.0;
            rows[symbol] = q.payload();
            if let Some(id) = response.value["depth_ids"].get(symbol) {
                rows[symbol]["depth_id"] = id.clone();
            }
        }
        Ok(rows)
    }
}

pub fn signal_market(source: &Value) -> Result<(Plugin, Value)> {
    let kind = source["kind"].as_str().unwrap_or_default();
    let broker = match kind {
        "broker" => source["broker_type"].as_str().unwrap_or_default(),
        "ctp" | "tq" | "gm" => kind,
        "tushare" => "rebalance_signal",
        _ => return Err(Error::invalid("未知的模拟行情来源")),
    };
    let plugin = resolve(broker)?;
    let market = match kind {
        "ctp" => ctp_market_config(&json!({"md_front":source["md_front"]}))?,
        "broker" => json!({}),
        _ => public::market_config(&plugin, source)?,
    };
    Ok((plugin, market))
}

pub(super) fn validate_sources(config: &Value, market: &str) -> Result<()> {
    if matches!(market, "cn_stock" | "cn_futures") {
        if !config["contract_rules"].is_null() {
            return Err(Error::invalid("该市场不使用合约保证金档位"));
        }
    } else {
        parameter_plugin(config, &json!(market))?;
    }
    Ok(())
}

fn parameter_plugin(config: &Value, market: &Value) -> Result<Plugin> {
    let broker = &config["contract_rules"]["broker_type"];
    let plugin = resolve(
        broker
            .as_str()
            .ok_or_else(|| Error::invalid("请在合约参数中设置模拟费率、杠杆和保证金档位"))?,
    )?;
    let source = &config["quote_source"];
    if plugin.manifest["independent_parameters"] != true
        || &plugin.descriptor()["market"]["id"] != market
        || (source["kind"] == "broker" && source["broker_type"] != *broker)
    {
        return Err(Error::invalid("合约参数来源与市场不匹配"));
    }
    Ok(plugin)
}
