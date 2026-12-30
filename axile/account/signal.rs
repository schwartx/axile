//! 合约模拟可用本地规则，或向指定来源账户只读查询。
use super::{broker::public, db, Error, Result as AccountResult};
use super::{
    pb::{SignalParameterRequest, SignalParameters},
    server::Replies,
    Account,
};
use crate::broker_registry::{ctp_market_config, resolve, Plugin};
use prost::Message;
use serde_json::{json, Value};
use std::sync::Arc;
use tokio::sync::{mpsc, oneshot, Mutex, Notify};
use tonic::{Status, Streaming};

type Query = (SignalParameterRequest, oneshot::Sender<SignalParameters>);
pub(super) struct Queries {
    sender: mpsc::Sender<Query>,
    pending: Mutex<mpsc::Receiver<Query>>,
    pub(super) closed: Notify,
}

impl Queries {
    pub fn new() -> Self {
        let (sender, pending) = mpsc::channel(1);
        Self {
            sender,
            pending: Mutex::new(pending),
            closed: Notify::new(),
        }
    }
}

pub(super) fn serve(
    account: Arc<Account>,
    mut input: Streaming<prost::bytes::Bytes>,
) -> Result<Replies, Status> {
    Ok(Box::pin(async_stream::try_stream! {
        let signals = account.signals.as_ref().ok_or_else(|| Status::failed_precondition("仅模拟账户可查询费率"))?;
        let mut pending = signals.pending.lock().await;
        while account.active() {
            let (request, mut reply) = tokio::select! {
                _ = signals.closed.notified() => break,
                Some(query) = pending.recv() => query,
                _ = input.message() => break,
            };
            if reply.is_closed() { continue; }
            yield request.encode_to_vec();
            let data = tokio::select! {
                data = input.message() => data,
                _ = reply.closed() => break,
                _ = signals.closed.notified() => break,
            };
            let Some(data) = data? else { break };
            let result = SignalParameters::decode(data)
                .map_err(|_| Status::invalid_argument("无效费率回执"))?;
            let _ = reply.send(result);
        }
    }))
}

impl Account {
    pub(super) fn contract_parameters(
        &self,
        account_id: i64,
        symbols: Vec<String>,
    ) -> AccountResult<Value> {
        let signals = self
            .signals
            .as_ref()
            .ok_or_else(|| Error::invalid("仅模拟账户可查询费率"))?;
        let mut fields = json!({});
        // 国内期货按合约串行查询柜台费率，单独计时，避免大批合约共享一次超时。
        let batch_size = if self.instrument_kind() == "futures" {
            1
        } else {
            50
        };
        for batch in symbols.chunks(batch_size) {
            let parent = super::trace::Operation::current();
            // @trace 向来源账户请求合约参数
            trace!(account_id, count = batch.len());
            let request = SignalParameterRequest {
                run_id: parent.map(|op| op.id().to_owned()),
                account_id,
                symbols: batch.to_vec(),
            };
            let reply = self.runtime.block_on(async {
                let (tx, rx) = oneshot::channel();
                let query = async {
                    signals.sender.send((request, tx)).await.ok()?;
                    rx.await.ok()
                };
                tokio::select! {
                    reply = query => reply.ok_or_else(|| Error::unavailable("费率查询连接已结束")),
                    _ = self.clock.wait_deadline(self.clock.monotonic() + 60.) =>
                        Err(Error::unavailable("费率查询超时")),
                }
            })?;
            trace!(received = reply.error.is_empty());
            if !reply.error.is_empty() {
                return Err(Error::unavailable(format!(
                    "来源账户 #{account_id} 查询合约参数失败：{}",
                    reply.error
                )));
            }
            let Value::Object(values) = serde_json::to_value(reply.parameters)? else {
                return Err(Error::invalid("缺少费率参数"));
            };
            fields.as_object_mut().unwrap().extend(values);
        }
        Ok(fields)
    }
}

// 本地柜台只能读写当前账户。来源账户凭据留在宿主，按行情清单筛选。
impl Account {
    pub(super) fn signal_lookup(self: &Arc<Self>, op: &str, args: Value) -> AccountResult<Value> {
        if self.signals.is_none() {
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
            (account["account_config"].clone(), account["market"].clone())
        };
        let source = &config["quote_source"];
        let follow = config["follow_account_id"].as_i64();
        if matches!(op, "signal_contracts" | "signal_contract") {
            // 仅本次换算共用校验后的来源，下一批重新核对账户及市场。
            let plugin = parameter_plugin(&self.path, &config, &market)?;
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
                let (_, plugin, market) = signal_market(&self.path, source, follow)?;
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
            if let Some(id) = follow {
                return self.contract_parameters(id, symbols);
            }
            if self.instrument_kind() == "futures" {
                return axile_storage::instrument_catalog::rules::parameters(&self.path, symbols)
                    .map_err(|e| Error::invalid(e.to_string()));
            }
            let plugin = parameter_plugin(&self.path, &config, &market)?;
            let rules = &config["contract_rules"];
            let request =
                json!({"symbols": symbols, "tiers":rules["tiers"], "fee_bps":rules["fee_bps"]});
            return Ok(public::read(&plugin, &Value::Null, "signal_parameters", &request)?.value);
        }
        if op != "signal_quotes" {
            return Err(Error::invalid("未知的账户资料查询"));
        }
        let kind = source["kind"].as_str().unwrap_or_default();
        if kind == "custom" {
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
        let (_, plugin, market) = signal_market(&self.path, source, follow)?;
        let operation = if kind == "broker" {
            "signal_quotes"
        } else {
            "subscribe"
        };
        let request = if operation == "subscribe" {
            json!({"symbols":symbols,"timeout":5.0,"contracts":{}})
        } else {
            args
        };
        let response = public::read(&plugin, &market, operation, &request)?;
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

fn linked(path: &str, id: i64) -> AccountResult<Value> {
    let account = db::account_get(path, &json!({"account_id":id}))?;
    if account.is_null()
        || !account["archived_at"].is_null()
        || account["broker_type"] == "rebalance_signal"
    {
        return Err(Error::invalid("请选择有效的来源账户"));
    }
    Ok(account)
}

/// 草稿试价和运行中的模拟柜台以同一套规则选择只读来源。
pub fn signal_market(
    path: &str,
    source: &Value,
    follow: Option<i64>,
) -> AccountResult<(Option<i64>, Plugin, Value)> {
    let kind = source["kind"].as_str().unwrap_or_default();
    let (broker, account) = match kind {
        "broker" => (source["broker_type"].as_str().unwrap_or_default(), follow),
        "ctp" => ("ctp", source["account_id"].as_i64()),
        "tq" | "gm" => (kind, None),
        "tushare" => ("rebalance_signal", None),
        _ => return Err(Error::invalid("未知的模拟行情来源")),
    };
    let plugin = resolve(broker)?;
    let mut market = if let Some(id) = account {
        let row = linked(path, id)?;
        if row["broker_type"] != broker {
            return Err(Error::invalid("来源账户交易接口不匹配"));
        }
        public::market_config(&plugin, &row["account_config"])?
    } else if kind == "broker" {
        json!({})
    } else {
        public::market_config(&plugin, source)?
    };
    if kind == "ctp" {
        market = ctp_market_config(&market)?;
    }
    Ok((account, plugin, market))
}

pub(super) fn validate_sources(path: &str, config: &Value, market: &str) -> AccountResult<()> {
    let source = &config["quote_source"];
    if source["kind"] == "ctp" {
        if let Some(id) = source["account_id"].as_i64() {
            if linked(path, id)?["broker_type"] != "ctp" {
                return Err(Error::invalid("请选择有效的 CTP 行情账户"));
            }
        }
    }
    if market == "cn_stock" {
        if !config["contract_rules"].is_null() || !config["follow_account_id"].is_null() {
            return Err(Error::invalid("股票模拟不使用合约参数"));
        }
    } else if market != "cn_futures"
        || !config["follow_account_id"].is_null()
        || !config["contract_rules"].is_null()
    {
        parameter_plugin(path, config, &json!(market))?;
    }
    Ok(())
}

fn parameter_plugin(path: &str, config: &Value, market: &Value) -> AccountResult<Plugin> {
    let (broker, capability) = if let Some(id) = config["follow_account_id"].as_i64() {
        (
            linked(path, id)?["broker_type"].clone(),
            "signal_parameters",
        )
    } else {
        (
            config["contract_rules"]["broker_type"].clone(),
            "independent_parameters",
        )
    };
    let plugin = resolve(
        broker
            .as_str()
            .ok_or_else(|| Error::invalid("请选择合约参数来源"))?,
    )?;
    let source = &config["quote_source"];
    if plugin.manifest[capability] != true
        || &plugin.descriptor()["market"]["id"] != market
        || (source["kind"] == "broker" && source["broker_type"] != broker)
    {
        return Err(Error::invalid("合约参数来源与市场不匹配"));
    }
    Ok(plugin)
}
