//! protobuf 边界。受理和终止一经提交，客户端断开不会取消账户操作。
use super::{db, execution::Command, pb, Account, Error, Result};
use prost::Message;
use serde_json::{json, Value};
use std::sync::Arc;
use tonic::Status;

mod preview;

fn read<T: Message + Default>(data: &[u8]) -> Result<T> {
    T::decode(data).map_err(|_| Error::invalid("请求格式错误"))
}

pub(super) async fn unary(
    account: Arc<Account>,
    method: String,
    web: bool,
    data: prost::bytes::Bytes,
) -> std::result::Result<Vec<u8>, Status> {
    dispatch(account, &method, web, data)
        .await
        .map_err(Error::status)
}

async fn dispatch(
    account: Arc<Account>,
    method: &str,
    web: bool,
    data: prost::bytes::Bytes,
) -> Result<Vec<u8>> {
    use pb::*;
    // 最后一笔配置保存可在切换进程时交付，具体的受理编号由 wait_config 校验。
    if method != "WaitConfig" {
        account.require_active()?;
    }
    let input = data.as_ref();
    let reply = match method {
        "Identify" => {
            read::<Empty>(input)?;
            Identity {
                protocol: super::PROTOCOL_VERSION,
                account_id: account.account_id,
                instance_id: account.instance.clone(),
                config_key: account.key.clone(),
            }
            .encode_to_vec()
        }
        "Shutdown" => {
            read::<Empty>(input)?;
            let _slot = account.reserve()?;
            let _orders = account
                .orders
                .try_lock()
                .map_err(|_| Error::busy("账户正在处理委托"))?;
            if account.repair.lock().unwrap().active() {
                return Err(Error::busy("账户正在修复历史数据"));
            }
            account.stop(false);
            Vec::new()
        }
        "Execute" => {
            let command = Command::new(read(input)?, web)?;
            let permits = account.admission();
            account
                .blocking(move |a| a.accept(command, permits, None))
                .await?
                .encode_to_vec()
        }
        "Terminate" => {
            let request = read(input)?;
            tokio::spawn(super::trace::Operation::inherit(
                account.terminate(request, web),
            ))
            .await??
            .encode_to_vec()
        }
        "ScheduleIdle" => {
            read::<Empty>(input)?;
            IdleWindow {
                idle: account.schedule_idle(),
            }
            .encode_to_vec()
        }
        "UpdateConfig" => account.update_config(read(input)?)?.encode_to_vec(),
        "WaitConfig" => {
            use config_result::Outcome;
            let mut saved = account.wait_config(read(input)?).await?;
            let outcome = if let Some(error) = saved.get_mut("error") {
                Outcome::Error(error.take().into())
            } else {
                Outcome::Account(serde_json::from_value(saved["account"].take())?)
            };
            ConfigResult {
                outcome: Some(outcome),
            }
            .encode_to_vec()
        }
        "CancelOrder" => {
            let request = read(input)?;
            let permit = account.orders.clone().lock_owned().await;
            let receipt = account
                .blocking(move |a| {
                    let _permit = permit;
                    a.cancel_order(request)
                })
                .await?;
            receipt.encode_to_vec()
        }
        "GetValuationQuotes" => {
            let request: Symbols = read(input)?;
            let Ok(permit) = account.reserve() else {
                return Ok(Vec::new());
            };
            let (cancelled, _receiver) = tokio::sync::oneshot::channel::<()>();
            account
                .blocking(move |a| {
                    let _slot = permit;
                    if !a.plugin.reference_quotes() {
                        return Err(Error::unsupported("此账户不支持参考行情"));
                    }
                    a.with_query(|broker| {
                        let mut quotes = Quotes::default();
                        for symbol in request.symbols {
                            if cancelled.is_closed() {
                                break;
                            }
                            match broker.reference_quote(&symbol) {
                                Ok(quote) => {
                                    quotes.quotes.insert(symbol, quote.into_quote());
                                }
                                Err(e)
                                    if e.code == tonic::Code::InvalidArgument
                                        || e.reason()
                                            .is_some_and(|s| s.starts_with("CATALOG.")) => {}
                                Err(e) => return Err(e),
                            }
                        }
                        Ok(quotes.encode_to_vec())
                    })
                })
                .await?
        }
        "CalculatePortfolio" | "PlanRebalance" => {
            let plan = method == "PlanRebalance";
            let request = read(input)?;
            let permit = if plan {
                account.reserve()?
            } else {
                account.slot.clone().lock_owned().await
            };
            let preview = account
                .blocking(move |a| {
                    let _permit = permit;
                    a.preview(request, plan)
                })
                .await?;
            if plan {
                preview.encode_to_vec()
            } else {
                preview.portfolio.unwrap().encode_to_vec()
            }
        }
        _ => {
            let name = method.to_owned();
            account.blocking(move |a| a.rpc(&name, &data)).await?
        }
    };
    Ok(reply)
}

impl Account {
    fn require_settlement_queries(&self) -> Result<()> {
        if self.plugin.manifest["settlement_queries"] != true {
            return Err(Error::unsupported("此账户不支持该查询"));
        }
        Ok(())
    }

    fn rpc(self: &Arc<Self>, method: &str, input: &[u8]) -> Result<Vec<u8>> {
        use pb::*;
        let response = match method {
            "QueryPlugin" => {
                let request = read::<PluginQuery>(input)?;
                let args: Value = serde_json::to_value(request.request)?;
                if args["broker_type"] != self.plugin.id() {
                    return Err(Error::invalid("查询的交易接口与账户不匹配"));
                }
                CommandResult {
                    result: Some(serde_json::from_value(super::broker::public::query(
                        &self.plugin,
                        &args,
                    ))?),
                }
                .encode_to_vec()
            }
            "GetExecution" => self.status(read(input)?)?.encode_to_vec(),
            "GetConnectionTable" => self.connection_table(read(input)?)?.encode_to_vec(),
            "GetInstruments" => self.instruments(read(input)?)?.encode_to_vec(),
            "Sync" => self.sync(read(input)?)?.encode_to_vec(),
            "GetAssets" => {
                read::<Empty>(input)?;
                if !self.ready()? {
                    return Err(Error::unavailable("账户账本尚未就绪"));
                }
                Assets {
                    assets: Some(self.ledger.assets_snapshot()?),
                }
                .encode_to_vec()
            }
            "GetQuota" => {
                let request: QuotaRequest = read(input)?;
                self.risk.sample(self, request.display)?.encode_to_vec()
            }
            "StageCorrections" => {
                let request: HistoryRequest = read(input)?;
                self.repair
                    .lock()
                    .unwrap()
                    .stage(serde_json::to_value(request.preview)?)?;
                Vec::new()
            }
            "RepairHistory" | "SaveCorrections" => {
                use super::history::Correction;
                let request = if method == "RepairHistory" {
                    Correction::Repair(read(input)?)
                } else {
                    Correction::Save(read(input)?)
                };
                serde_json::from_value::<CorrectionResult>(self.correct(request)?)?.encode_to_vec()
            }
            "GetRepairTrades" => {
                read::<Empty>(input)?;
                self.current()?;
                if !self.uses_catalog() {
                    return Err(Error::unsupported("柜台成交补录需要期货合约资料"));
                }
                let _guard = self.resources.lock().unwrap();
                let broker = self.require_ready()?;
                let rows = self
                    .risk
                    .scoped(self, "order_query", || broker.repair_trades())?;
                Trades {
                    rows: serde_json::from_value(Value::Array(rows))?,
                }
                .encode_to_vec()
            }
            _ => {
                let _slot = self.reserve()?;
                self.exclusive(method, input)?
            }
        };
        Ok(response)
    }

    fn exclusive(&self, method: &str, input: &[u8]) -> Result<Vec<u8>> {
        use pb::*;
        match method {
            "Connect" | "Disconnect" => {
                if self.plugin.manifest["signal"] == true {
                    return Err(Error::unsupported("调仓信号无需交易连接"));
                }
                self.current()?;
                if method == "Connect" {
                    let request: ConnectRequest = read(input)?;
                    self.connect(request.force, request.connect_account)?;
                } else {
                    read::<Empty>(input)?;
                    self.disconnect()?;
                }
                Ok(self.connection_frame()?.encode_to_vec())
            }
            "GetIncomeStatement" => {
                let date: StatementDate = read(input)?;
                let rows =
                    self.with_query(|broker| broker.query_json("income", json!(date.day)))?;
                Ok(IncomeStatement { rows }.encode_to_vec())
            }
            "GetSimulationRules" | "GetSimulationFee" => {
                if self.plugin.manifest["simulation_import"] != true {
                    return Err(Error::unsupported("该交易接口不支持导入模拟参数"));
                }
                if method == "GetSimulationRules" {
                    read::<Empty>(input)?;
                    let mut rules: SimulationRules = self
                        .with_query(|broker| broker.query_json("simulation_rules", Value::Null))?;
                    rules.rows.retain(|row| {
                        if !row.symbol.is_empty() && super::orders::valid_symbol(&row.symbol) {
                            return true;
                        }
                        rules.failures.push(SimulationFailure {
                            symbol: row.symbol.clone(),
                            reason: "Axile 暂不支持此合约代码".into(),
                            action: "请跳过该合约，重新连接无法解决。".into(),
                        });
                        false
                    });
                    rules.instance_id.clone_from(&self.instance);
                    return Ok(rules.encode_to_vec());
                }
                let request = read::<SimulationFeeRequest>(input)?;
                if request.instance_id != self.instance {
                    return Err(Error::unavailable("来源账户已重启，请重新读取合约"));
                }
                if request.symbol.is_empty() || !super::orders::valid_symbol(&request.symbol) {
                    return Err(Error::invalid("请指定有效合约"));
                }
                let fee: SimulationFee = self.with_query(|broker| {
                    broker.query_json("simulation_fee", json!(request.symbol))
                })?;
                Ok(fee.encode_to_vec())
            }
            "GetMarginRates" | "GetCommissionRates" | "GetSignalRates" => {
                let symbol = read::<Symbol>(input)?.symbol;
                if method != "GetSignalRates" {
                    let letters = symbol.bytes().take_while(u8::is_ascii_alphabetic).count();
                    let digits = &symbol.as_bytes()[letters..];
                    if symbol.len() > 32
                        || letters == 0
                        || !(3..=4).contains(&digits.len())
                        || !digits.iter().all(u8::is_ascii_digit)
                    {
                        return Err(Error::invalid("无效的期货合约"));
                    }
                }
                self.require_settlement_queries()?;
                let operation = match method {
                    "GetMarginRates" => "margin_rates",
                    "GetCommissionRates" => "commission_rates",
                    _ => "signal_rates",
                };
                let rates = self.with_query(|broker| broker.rates(operation, &symbol))?;
                Ok(serde_json::from_value::<Rates>(rates)?.encode_to_vec())
            }
            "GetSettlementInfo" => {
                self.require_settlement_queries()?;
                let date: StatementDate = read(input)?;
                Ok(
                    serde_json::from_value::<Settlement>(self.statement(&date.day)?)?
                        .encode_to_vec(),
                )
            }
            _ => Err(Error::unsupported("未知账户方法")),
        }
    }

    pub(super) fn preheat_fees(&self) -> Result<()> {
        let result = self.statement("")?;
        if let Some([document]) = result["documents"].as_array().map(Vec::as_slice) {
            db::settlement_fees(
                &self.path,
                &json!({"account_id":self.account_id,"config_key":self.key,
                "trading_day":document["trading_day"],"currency":document["currency"],"content":document["content"]}),
            )?;
        }
        Ok(())
    }

    fn statement(&self, day: &str) -> Result<Value> {
        let mut result = self
            .with_query(|broker| broker.query("statement", json!(day)))?
            .value;
        let documents = result["documents"]
            .as_array_mut()
            .ok_or_else(|| Error::invalid("结算单缺少文档"))?;
        for doc in documents.iter_mut() {
            let parsed = axile_storage::settlement_trading_day(
                doc["content"].as_str().unwrap_or_default(),
                doc["trading_day"].as_str().unwrap_or_default(),
            )
            .map_err(Error::invalid)?;
            doc["trading_day"] = json!(parsed);
        }
        documents.retain(|d| {
            !d["content"].as_str().unwrap_or_default().trim().is_empty()
                && (day.is_empty() || d["trading_day"] == day)
        });
        if !documents.is_empty()
            && documents
                .iter()
                .all(|d| matches!(d["currency"].as_str(), Some("" | "CNY")))
        {
            let saved = db::statements(
                &self.path,
                &json!({"op":"save","account_id":self.account_id,"config_key":self.key,
                "now":self.clock.now(),"documents":documents}),
            )?;
            for document in documents {
                document
                    .as_object_mut()
                    .unwrap()
                    .extend(saved.as_object().unwrap().clone());
            }
        }
        Ok(result)
    }
}
