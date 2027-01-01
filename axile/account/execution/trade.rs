//! 组合交付目标和持仓保护声明。账户确认执行启动后才提交保护。
use super::{db, Account, Control, Error, Result};
use super::{driver, planning};
use crate::runtime::conditional::PositionPlan;
use axile_accounting::conclusion;
use axile_accounting::market::{CalendarStatus, MarketSchedule, MarketSession};
use serde_json::{json, Value};
use std::sync::Arc;
use uuid::Uuid;

struct Rebalance {
    portfolio: i64,
    snapshot: Value,
    protections: Vec<PositionPlan>,
}

pub(super) struct Trade<'a> {
    account: &'a Account,
    row: &'a Value,
    key: &'a str,
    clear: bool,
    control: Arc<Control>,
    facts: Value,
}

impl<'a> Trade<'a> {
    pub fn new(account: &'a Account, row: &'a Value, control: Arc<Control>) -> Self {
        Self {
            account,
            row,
            key: row["execution_id"].as_str().unwrap(),
            clear: row["kind"] == "clear_positions",
            control,
            facts: Value::Null,
        }
    }

    pub fn run(&mut self, market: MarketSession) -> Result<()> {
        let account = self.account;
        let outcome = if market.status == CalendarStatus::Unavailable {
            Err(Error::invalid("交易日历不可用，无法确认交易时段"))
        } else if !market.allows(account.clock.shanghai()) {
            let (code, issue) = account.ledger.lock().closed_reason(false);
            let result = json!({"execution_kind":self.row["kind"],"broker_type":account.plugin.id(),
                "status":if issue.is_some() {"BLOCKED"}else{"NOOP"},"success":issue.is_none(),"reason_code":code,
                "outcome_reason":issue.unwrap_or(conclusion::CLOSED_MESSAGE),"symbol_results":{}});
            return account.finish(self.row, result, issue, None);
        } else {
            self.control
                .checkpoint(None)
                .and_then(|_| self.run_open_market(&market))
        };
        match outcome {
            Ok(Some(mut request)) => {
                account.commit(&mut request)?;
                if request["resident_bases"]
                    .as_array()
                    .is_some_and(|rows| !rows.is_empty())
                {
                    let _gate = account.residents.gate.blocking_write();
                    account.configure_instances()?;
                }
                Ok(())
            }
            Ok(None) => Ok(()),
            Err(mut error) => {
                let current = account.receipt(self.key)?;
                if current["status"] == "TERMINATED" {
                    return Ok(());
                }
                if let Some(feedback) = error.details.get("termination") {
                    return account.finish_termination(&current, Some(feedback));
                }
                error.details["execution_kind"] = self.row["kind"].clone();
                // @trace 调仓执行失败
                trace!();
                let facts = (!self.facts.is_null()).then_some(&self.facts);
                account.finish(self.row, *error.details, Some(&error.message), facts)
            }
        }
    }

    fn run_open_market(&mut self, market: &MarketSession) -> Result<Option<Value>> {
        let account = self.account;
        account.current()?;
        if account.plugin.manifest["signal"] == true {
            account.load_simulation()?;
        } else {
            account.connect(false, false)?;
        }
        account.current()?;
        if !account.broker_ready()? {
            return Err(Error::unavailable("执行前必须完成账户核对"));
        }
        let row = account.receipt(self.key)?;
        if row["status"] != "RUNNING" || !row["started_at"].is_null() {
            return Ok(None);
        }
        let config = account.config.lock().unwrap().clone();
        let timeout = config[if self.clear {
            "clear_timeout"
        } else {
            "execution_timeout"
        }]
        .as_i64()
        .unwrap_or_default();
        account.prepare_portfolio(self.clear)?;
        self.control.start(timeout);
        self.checkpoint()?;
        let result = self.prepare(&config, market);
        let _resources = account.resources.lock().unwrap();
        let mut result = result;
        if let Err(e) = &mut result {
            if let Some(orders) = account.ledger.order_results(self.key) {
                if let Some(termination) = e.details.get_mut("termination") {
                    termination["raw_result"] = json!({"symbol_results":orders});
                } else {
                    e.details["symbol_results"] = orders;
                }
            }
        }
        if account.risk.executing(self.key) {
            account.finish_quota();
            account.ledger.lock().end_execution();
        }
        result
    }

    fn checkpoint(&self) -> Result<()> {
        self.account
            .ledger
            .read(|book| self.control.checkpoint(book.interruption()))
    }

    fn bind(&self) -> Result<()> {
        let account = self.account;
        let _resources = account.resources.lock().unwrap();
        account.require_ready()?;
        if !account.risk.executing(self.key) {
            account.ledger.lock().prepare_execution(self.key)?;
            if let Err(error) = account
                .risk
                .open(account, self.key, None, Some(&self.control))
            {
                account.ledger.lock().end_execution();
                return Err(error);
            }
        }
        Ok(())
    }

    fn prepare(&mut self, config: &Value, market: &MarketSession) -> Result<Option<Value>> {
        let account = self.account;
        let rebalance = if self.clear {
            self.facts = json!({"algorithm":account.clear_algorithm(config),"close_all_positions":true,
                "product_algorithms":{},"target_mode":"weight","forbidden_symbols":[],"risk_symbols":[]});
            None
        } else {
            Some(self.rebalance(config, market)?)
        };
        let configured = config["execution_notification_code"]
            .as_str()
            .is_some_and(|s| !s.is_empty());
        let supplement = self.row["independent_request"] == 0;
        let server_notification = configured || supplement;
        if server_notification {
            self.facts["server_notification"] = json!(true);
        }
        let notification = if configured {
            db::asset_snapshot_latest(&account.path,&json!({"account_id":account.account_id,"include_unit_values":true,"follow_only":false}))
                .unwrap_or_else(|_| {
                    // @trace 读取通知备用快照失败
                    trace!();
                    Value::Null
                })
        } else {
            Value::Null
        };
        self.facts["broker_type"] = config["broker_type"].clone();
        self.facts["futures_close_policy"] = config["futures_close_policy"].clone();
        self.facts["trade_rules"] = config["trade_rules"]
            .as_object()
            .map_or_else(|| json!({}), |v| json!(v));
        self.facts["execution_timeout"] = config[if self.clear {
            "clear_timeout"
        } else {
            "execution_timeout"
        }]
        .clone();
        let label = if self.facts["product_algorithms"]
            .as_object()
            .is_some_and(|p| !p.is_empty())
        {
            "按品种"
        } else {
            self.facts["algorithm"]["method"]
                .as_str()
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    Error::invalid(if self.clear {
                        "账户未配置清仓算法"
                    } else {
                        "账户未配置调仓算法"
                    })
                })?
        };
        self.checkpoint()?;
        if !account.broker_ready()? {
            return Err(Error::unavailable("账户未就绪"));
        }
        let mut start = json!({"execution_id":self.key,"account_id":account.account_id,"instance_id":account.instance,"algorithm":label});
        account.stamp_market(market, &mut start);
        start["started_at"] = start["now"].clone();
        if db::start(&account.path, &start)? != true {
            return Ok(None);
        }
        if supplement {
            account.inherit_takeovers(self.key)?;
        }
        if let Some(Rebalance {
            portfolio,
            mut snapshot,
            protections,
        }) = rebalance
        {
            snapshot["calculated_at"] = json!(account.clock.now());
            db::append_account_target(&account.path, &snapshot)?;
            // 只有启动事务确认未取消、补发仍有效，并继承本链接管记录后，声明才能生效。
            if !protections.is_empty() {
                self.checkpoint()?;
                account.protect_strategy(self.key, portfolio, protections)?;
            }
        }
        self.bind()?;
        account.progress(self.key, "snapshot");
        let outcome = self.execute(config, market, notification);
        let reason = match &outcome {
            Ok((_, status)) => status.as_str(),
            Err(error) if error.details.get("termination").is_some() => "terminated",
            Err(_) => "failed",
        };
        account.replay_end(reason);
        if let Err(error) = &outcome {
            if error.code == tonic::Code::DeadlineExceeded
                || error
                    .reason()
                    .is_some_and(|code| code.starts_with("CATALOG."))
            {
                self.checkpoint()?;
            }
        }
        outcome.map(|(request, _)| Some(request))
    }

    fn rebalance(&mut self, config: &Value, market: &MarketSession) -> Result<Rebalance> {
        let account = self.account;
        account.require_portfolio()?;
        let context = db::portfolio_operation(
            &account.path,
            &json!({"op":"bound_context","account_id":account.account_id}),
        )?;
        let portfolio = context["portfolio_id"]
            .as_i64()
            .ok_or_else(|| Error::invalid("无法调仓，该账户未绑定组合"))?;
        let code = context["portfolio"]["custom_calc_py_code"]
            .as_str()
            .ok_or_else(|| {
                Error::invalid(format!(
                    "无法调仓，该账户绑定的组合不存在, 组合id: {portfolio}"
                ))
            })?;
        self.bind()?;
        let (long, short) = account.leverages(config);
        // Even a constant target needs a reconciled account snapshot for sizing.
        account.broker()?.initial_assets(self.key, false)?;
        self.checkpoint()?;
        let mut raw = (account.strategy.portfolio)(
            account,
            code,
            Some(self.key),
            &json!({"long_leverage":long,"short_leverage":short,"weight_precision":config["weight_precision"]}),
        )?;
        self.checkpoint()?;
        let mode = &raw["mode"];
        let precision = config["weight_precision"].as_f64().unwrap();
        let hedge = account.signal_hedge(config);
        let normalized = normalize(&raw, long, short, precision, account.uses_catalog(), hedge)?;
        let previous = db::execution_read(
            &account.path,
            &json!({"op":"last_target","account_id":account.account_id,"target_mode":mode}),
        )?;
        let mut snapshot = json!({"op":"append","by_account":true,"portfolio_id":portfolio,"account_id":account.account_id,
            "raw_weights":raw["targets"],"target_mode":mode,"normalized_weights":normalized,"source":"execution","execution_id":self.key,
            "sizing_config":db::sizing_config(config,long,short)});
        self.facts = account.select_algorithm(config)?;
        self.facts["last_target"] = previous["target"]
            .as_object()
            .map_or_else(|| json!({}), |v| json!(v));
        self.facts["strategy_target"] = raw["targets"].clone();
        self.facts["target_mode"] = mode.clone();
        self.facts["curr_target"] = normalized;
        self.facts["enhanced_symbols"] = json!(account.enhanced_symbols());
        self.facts["signal_hedge"] = json!(hedge);
        self.facts["sizing_context"] =
            json!({"long_leverage":long,"short_leverage":short,"weight_precision":precision});
        self.facts["require_portfolio_positions"] = json!(true);
        for name in ["forbidden_symbols", "risk_symbols"] {
            self.facts[name] = config[name]
                .as_array()
                .map_or_else(|| json!([]), |items| json!(items));
        }
        if raw["closed_symbols"]
            .as_array()
            .is_some_and(|s| !s.is_empty())
        {
            snapshot["portfolio_closed_symbols"] = raw["closed_symbols"].clone();
            self.facts["portfolio_closed_symbols"] = raw["closed_symbols"].clone();
        }
        if market.schedule == MarketSchedule::CnStock {
            self.facts["stock_session"] =
                json!({"phase":market.phase,"trading_day":market.day.to_string()});
        }
        let protections = raw
            .get_mut("protections")
            .map(|requests| serde_json::from_value(requests.take()))
            .transpose()?
            .unwrap_or_default();
        Ok(Rebalance {
            portfolio,
            snapshot,
            protections,
        })
    }

    fn execute(
        &mut self,
        config: &Value,
        market: &MarketSession,
        notification: Value,
    ) -> Result<(Value, String)> {
        let account = self.account;
        let positions = self.facts["require_portfolio_positions"] == true;
        let assets = account.broker()?.initial_assets(self.key, positions)?;
        if self.clear {
            let (target, previous) = account
                .ledger
                .clear_targets(account.broker()?.state()?.split_positions)?;
            self.facts["curr_target"] = target;
            self.facts["last_target"] = previous;
        }
        let held = account.ledger.lock().held_symbols()?;
        let plan = planning::prepare_plan(
            &held,
            &self.facts,
            self.clear,
            account.uses_catalog(),
            market,
            account.clock.shanghai(),
        )?;
        self.checkpoint()?;
        let mut public = json!({});
        for field in [
            "id",
            "name",
            "market",
            "broker_type",
            "brokerage",
            "remark",
            "portfolio_id",
            "weight_precision",
            "long_leverage",
            "short_leverage",
        ] {
            public[field] = config[field].clone();
        }
        self.facts["feishu_account"] = public;
        let symbols: Vec<_> = if self.clear {
            assets.1.iter().map(|p| p.0.clone()).collect()
        } else {
            self.facts["curr_target"]
                .as_object()
                .unwrap()
                .keys()
                .cloned()
                .collect()
        };
        account.replay_begin(self.key, symbols);
        self.facts["portfolio_closed_symbols"] = json!(plan.start.targets.closed_symbols());
        db::freeze_execution_input(
            &account.path,
            &json!({"account_id":account.account_id,"execution_id":self.key,
            "created_at":account.clock.now(),"input_id":Uuid::new_v4().to_string(),"payload":self.facts,"before_assets":super::ledger::snapshot::basis_json(&assets)}),
        )?;
        self.checkpoint()?;
        account.progress(self.key, "planning");
        if !self.clear {
            account.retire_closed_bases(&plan.closed_exits)?;
        }
        let raw = if plan.all_closed {
            account.ledger.closed_result(account.clock.time_us())?
        } else {
            account
                .ledger
                .lock()
                .initial_execution(Some(self.key), positions)?;
            let inputs = planning::Inputs {
                trigger: self.row["trigger_source"].as_str().unwrap().into(),
                account_id: account.account_id,
                deadlines: plan.deadlines,
                quantity: self.facts["target_mode"] == "quantity",
                algorithm: self.facts["algorithm"].clone(),
                product_algorithms: self.facts["product_algorithms"].clone(),
                trade_rules: self.facts["trade_rules"].clone(),
                futures_close_policy: super::pricing::close_policy(&self.facts)?,
                stock_session: (!self.clear && market.schedule == MarketSchedule::CnStock)
                    .then_some((market.phase, market.day)),
            };
            let result =
                driver::drive(account, self.key, self.control.clone(), plan.start, inputs)?;
            account.progress(self.key, "settling");
            result
        };
        account.stage_result(
            self.row,
            &self.facts,
            raw,
            self.control.elapsed(),
            notification,
        )
    }
}

pub fn normalize(
    raw: &Value,
    long: f64,
    short: f64,
    precision: f64,
    local_symbols: bool,
    hedge: bool,
) -> Result<Value> {
    let mut targets = raw["targets"].clone();
    // 交易目标与持仓必须共用本地键，否则同一合约会同时生成建仓和清仓两条指令。
    if local_symbols {
        let names = targets.as_object().unwrap().keys().map(String::as_str);
        let closed = raw["closed_symbols"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str);
        for symbol in names.chain(closed) {
            // 本地期权的行权价可以带小数点。
            let qualified = symbol
                .split_once('.')
                .is_some_and(|(venue, _)| venue.bytes().all(|b| b.is_ascii_alphabetic()));
            if qualified || symbol.trim() != symbol {
                return Err(Error::invalid(format!(
                    "交易目标请使用不带交易所前缀的本地合约代码: {symbol}"
                )));
            }
        }
    }
    for (symbol, value) in targets.as_object_mut().unwrap() {
        let weight = value
            .as_f64()
            .ok_or_else(|| Error::invalid("目标数量无效"))?;
        let is_short = match planning::side(symbol) {
            Some((_, short)) if hedge && weight >= 0. => short,
            _ if hedge => {
                return Err(Error::invalid(format!(
                    "{symbol} 双向目标须使用 :LONG 或 :SHORT 后缀和非负数量"
                )))
            }
            Some(_) => return Err(Error::invalid("单向目标请使用带符号的数量或权重")),
            None => weight < 0.,
        };
        if raw["mode"] == "weight" {
            let scaled = weight * if is_short { short } else { long };
            // 兼容 Python 的 round(round(scaled / precision) * precision, 6)。
            // 内层 round 返回整数，负权重舍入到零时不保留负号。
            let steps = (scaled / precision).round_ties_even();
            let amount = if steps == 0. { 0. } else { steps * precision };
            *value = json!(format!("{amount:.6}").parse::<f64>().unwrap());
        }
    }
    Ok(targets)
}

impl Account {
    pub(in crate::runtime) fn signal_hedge(&self, config: &Value) -> bool {
        self.plugin.manifest["signal"] == true
            && self.instrument_kind() != "stock"
            && config["account_config"]["follow_hedge"] == true
    }

    pub(in crate::runtime) fn leverages(&self, config: &Value) -> (f64, f64) {
        let defaults = &self.plugin.descriptor()["defaults"];
        let leverage = |field: &str| {
            config[field]
                .as_f64()
                .or_else(|| defaults[field].as_f64())
                .unwrap()
        };
        (leverage("long_leverage"), leverage("short_leverage"))
    }

    fn clear_algorithm(&self, config: &Value) -> Value {
        if !config["empty_positions_algorithm"].is_null() {
            return config["empty_positions_algorithm"].clone();
        }
        let default = &self.plugin.descriptor()["defaults"]["empty_positions_algorithm"];
        if default.is_null() {
            json!({"method":"SINGLE-MAKER","params":{}})
        } else {
            default.clone()
        }
    }

    pub(super) fn admission_algorithm(&self, clear: bool) -> Option<String> {
        let config = self.config.lock().unwrap();
        if !clear
            && (config["algorithm_schedule"]
                .as_array()
                .is_some_and(|s| !s.is_empty())
                || config["product_algorithms"]
                    .as_object()
                    .is_some_and(|v| !v.is_empty()))
        {
            return None;
        }
        let algorithm = if clear {
            self.clear_algorithm(&config)
        } else {
            config["algorithm"].clone()
        };
        algorithm["method"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(String::from)
    }
}
