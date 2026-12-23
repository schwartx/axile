//! 国内期货读取本地品种规则。私有费率只向模拟账户指定的来源查询。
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
use tokio::sync::{mpsc, oneshot, Mutex};
use tonic::{Status, Streaming};

type Query = (SignalParameterRequest, oneshot::Sender<SignalParameters>);
pub(super) struct Queries {
    sender: mpsc::Sender<Query>,
    pending: Mutex<mpsc::Receiver<Query>>,
}

impl Queries {
    pub fn new() -> Self {
        let (sender, pending) = mpsc::channel(1);
        Self {
            sender,
            pending: Mutex::new(pending),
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
        loop {
            let (request, mut reply) = tokio::select! {
                Some(query) = pending.recv() => query,
                _ = input.message() => break,
            };
            if reply.is_closed() { continue; }
            yield request.encode_to_vec();
            let data = tokio::select! {
                data = input.message() => data,
                _ = reply.closed() => break,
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
        account_id: Option<i64>,
        symbols: Vec<String>,
    ) -> AccountResult<Value> {
        let Some(account_id) = account_id else {
            return axile_storage::instrument_catalog::rules::parameters(&self.path, symbols)
                .map_err(|e| Error::invalid(e.to_string()));
        };
        let signals = self
            .signals
            .as_ref()
            .ok_or_else(|| Error::invalid("仅模拟账户可查询费率"))?;
        let mut fields = json!({});
        for batch in symbols.chunks(50) {
            let request = SignalParameterRequest {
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
            if !reply.error.is_empty() {
                return Err(Error::unavailable(reply.error));
            }
            let values: serde_json::Map<String, Value> =
                serde_json::from_slice(&reply.parameters_json)
                    .map_err(|e| Error::invalid(e.to_string()))?;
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
                for follow in [true, false] {
                    let mut row = db::asset_snapshot_latest(
                        &self.path,
                        &json!({"account_id":id,"follow_only":follow}),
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
        let config = self.config.lock().unwrap()["account_config"].clone();
        let source = &config["quote_source"];
        let follow = config["follow_account_id"].as_i64();
        if op == "signal_contract" {
            let account = linked(
                &self.path,
                follow.ok_or_else(|| Error::invalid("请选择合约参数账户"))?,
            )?;
            let plugin = resolve(account["broker_type"].as_str().unwrap_or_default())?;
            if plugin.manifest["signal_parameters"] != true
                || plugin.descriptor()["market"]["id"] != self.config.lock().unwrap()["market"]
            {
                return Err(Error::invalid("合约参数来源与市场不匹配"));
            }
            return Ok(public::read(&plugin, &Value::Null, op, &args)?.value);
        }
        let symbols: Vec<String> = serde::Deserialize::deserialize(&args["symbols"])?;
        if op == "signal_parameters" {
            let account = if self.instrument_kind() == "futures" {
                None
            } else {
                Some(follow.ok_or_else(|| Error::invalid("请选择合约参数账户"))?)
            };
            return self.contract_parameters(account, symbols);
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
            return (hooks.custom_quotes)(source["code"].as_str().unwrap_or_default(), symbols);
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
        let quotes = public::read(&plugin, &market, operation, &request)?.quotes;
        let mut rows = json!({});
        for q in quotes {
            rows[&q.row.0] = q.payload();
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
    if !matches!(market, "cn_futures" | "cn_stock") {
        let id = config["follow_account_id"]
            .as_i64()
            .ok_or_else(|| Error::invalid("请选择合约参数账户"))?;
        let account = linked(path, id)?;
        let broker = account["broker_type"].as_str().unwrap_or_default();
        let plugin = resolve(broker)?;
        if plugin.manifest["signal_parameters"] != true
            || plugin.descriptor()["market"]["id"] != market
            || (source["kind"] == "broker" && source["broker_type"] != broker)
        {
            return Err(Error::invalid("合约参数来源与市场不匹配"));
        }
    }
    Ok(())
}
