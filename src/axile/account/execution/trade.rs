//! 组合只交付原始目标。算法选择、精度、启动事务、输入冻结和结果提交由账户决定。
use super::{db, Account, Control, Error, Market, Result};
use crate::host::Algorithm;
use axile_accounting::conclusion;
use serde_json::{json, Value};
use std::sync::Arc;
use uuid::Uuid;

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

    pub fn run(&mut self, market: Market, ready: Result<()>) -> Result<()> {
        let account = self.account;
        let outcome = if market.status == "unavailable" {
            Err(Error::invalid("交易日历不可用，无法确认交易时段"))
        } else if !market.allows(account.clock.shanghai()) {
            let (code, issue) = account.ledger.closed_reason()?;
            let result = json!({"execution_kind":self.row["kind"],"broker_type":account.broker_type,
                "status":if issue.is_some() {"BLOCKED"}else{"NOOP"},"success":issue.is_none(),"reason_code":code,
                "outcome_reason":issue.unwrap_or(conclusion::CLOSED_MESSAGE),"symbol_results":{}});
            return account.finish(self.row, result, issue, None);
        } else {
            ready.and_then(|_| self.connected(&market))
        };
        match outcome {
            Ok(Some(request)) => account.commit(&request),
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
                eprintln!(
                    "账户 {} 执行 {} 失败 {}",
                    account.account_id, self.key, error.message
                );
                let facts = (!self.facts.is_null()).then_some(&self.facts);
                account.finish(self.row, *error.details, Some(&error.message), facts)
            }
        }
    }

    fn connected(&mut self, market: &Market) -> Result<Option<Value>> {
        let account = self.account;
        account.current()?;
        account.connect(false, false)?;
        account.current()?;
        if !account.ready()? {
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
        self.control.start(timeout);
        self.checkpoint()?;
        let algorithm = account
            .sdk
            .algorithm(self.key, self.clear, self.control.clone())?;
        let result = self.prepare(&config, market, &algorithm);
        let _resources = account.resources.lock().unwrap();
        let mut result = result;
        if let Err(e) = &mut result {
            if let Ok(Some(orders)) = account.ledger.execution_orders(self.key) {
                if let Some(termination) = e.details.get_mut("termination") {
                    termination["raw_result"] = json!({"symbol_results":orders});
                } else {
                    e.details["symbol_results"] = orders;
                }
            }
        }
        if account.risk.executing(self.key) {
            account.finish_quota();
            account.ledger.end_execution()?;
        }
        result
    }

    fn checkpoint(&self) -> Result<()> {
        self.control
            .checkpoint(self.account.ledger.interruption()?.as_deref())
    }

    fn bind(&self, algorithm: &Algorithm, trigger: &str, label: Option<&str>) -> Result<()> {
        let account = self.account;
        let _resources = account.resources.lock().unwrap();
        account.require_ready()?;
        algorithm.context(trigger, label)?;
        if !account.risk.executing(self.key) {
            account.ledger.prepare_execution(self.key)?;
            if let Err(error) = account
                .risk
                .open(account, self.key, None, Some(&self.control))
            {
                account.ledger.end_execution()?;
                return Err(error);
            }
        }
        Ok(())
    }

    fn prepare(
        &mut self,
        config: &Value,
        market: &Market,
        algorithm: &Algorithm,
    ) -> Result<Option<Value>> {
        let account = self.account;
        let snapshot = if self.clear {
            self.facts = json!({"algorithm":account.clear_algorithm(config),"close_all_positions":true,
                "product_algorithms":{},"target_mode":"weight","forbidden_symbols":[],"risk_symbols":[]});
            None
        } else {
            Some(self.rebalance(config, market, algorithm)?)
        };
        let configured = config["execution_notification_code"]
            .as_str()
            .is_some_and(|s| !s.is_empty());
        let server_notification = configured || self.row["independent_request"] == 0;
        if server_notification {
            self.facts["server_notification"] = json!(true);
        }
        let notification = if configured {
            db::asset_snapshot_latest(&account.path,&json!({"account_id":account.account_id,"include_unit_values":true,"follow_only":false}))
                .unwrap_or_else(|e|{eprintln!("通知备用快照读取失败 {e}");Value::Null})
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
        if !account.ready()? {
            return Err(Error::unavailable("账户未就绪"));
        }
        let mut start = json!({"execution_id":self.key,"account_id":account.account_id,"instance_id":account.instance,"algorithm":label});
        market.stamp(account, &mut start);
        start["started_at"] = start["now"].clone();
        if db::start(&account.path, &start)? != true {
            return Ok(None);
        }
        if let Some(mut snapshot) = snapshot {
            snapshot["calculated_at"] = json!(account.clock.now());
            db::target_operation(&account.path, &snapshot)?;
        }
        self.bind(
            algorithm,
            self.row["trigger_source"].as_str().unwrap(),
            Some(label),
        )?;
        account.progress(self.key, "snapshot");
        let outcome = self.execute(config, market, algorithm, notification);
        let reason = match &outcome {
            Ok((_, status)) => status.as_str(),
            Err(error) if error.details.get("termination").is_some() => "terminated",
            Err(_) => "failed",
        };
        account.replay.end(self.key, reason);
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

    fn rebalance(
        &mut self,
        config: &Value,
        market: &Market,
        algorithm: &Algorithm,
    ) -> Result<Value> {
        let account = self.account;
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
        self.bind(algorithm, "portfolio_calculation", None)?;
        let (long, short) = account.leverages(config);
        let raw=account.sdk.portfolio(code,self.key,&json!({"long_leverage":long,"short_leverage":short,"weight_precision":config["weight_precision"]}))?;
        self.checkpoint()?;
        let mode = &raw["mode"];
        let precision = config["weight_precision"].as_f64().unwrap();
        let normalized = normalize(&raw, long, short, precision);
        let previous = db::execution_read(
            &account.path,
            &json!({"op":"last_target","account_id":account.account_id,"target_mode":mode}),
        )?;
        let mut snapshot = json!({"op":"append","by_account":true,"portfolio_id":portfolio,"account_id":account.account_id,
            "raw_weights":raw["targets"],"target_mode":mode,"normalized_weights":normalized,"source":"execution","execution_id":self.key});
        self.facts = account.select_algorithm(config)?;
        self.facts["last_target"] = previous["target"]
            .as_object()
            .map_or_else(|| json!({}), |v| json!(v));
        self.facts["strategy_target"] = raw["targets"].clone();
        self.facts["target_mode"] = mode.clone();
        self.facts["curr_target"] = normalized;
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
        if market.broker == "gm" {
            self.facts["gm_session"] = market.stock_session();
        }
        Ok(snapshot)
    }

    fn execute(
        &mut self,
        config: &Value,
        market: &Market,
        algorithm: &Algorithm,
        notification: Value,
    ) -> Result<(Value, String)> {
        let account = self.account;
        let positions = self.facts["require_portfolio_positions"] == true;
        if self.clear {
            algorithm.read_assets(false, false)?;
            let (target, previous) = account
                .ledger
                .clear_targets(account.sdk.split_positions()?)?;
            self.facts["curr_target"] = target;
            self.facts["last_target"] = previous;
        }
        account
            .sdk
            .resolve_symbols(&mut self.facts, Some(self.key))?;
        if !self.clear {
            algorithm.read_assets(positions, self.facts["target_mode"] == "quantity")?;
        }
        let plan = algorithm.prepare(&self.facts, market.window(account.clock.shanghai()))?;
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
            plan.assets["positions"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|p| p["symbol"].as_str())
                .collect()
        } else {
            self.facts["curr_target"]
                .as_object()
                .unwrap()
                .keys()
                .map(String::as_str)
                .collect()
        };
        account.replay.begin(self.key, symbols);
        if !plan.closed_symbols.is_empty() {
            self.facts["portfolio_closed_symbols"] = json!(plan.closed_symbols);
        }
        db::freeze_execution_input(
            &account.path,
            &json!({"account_id":account.account_id,"execution_id":self.key,
            "created_at":account.clock.now(),"input_id":Uuid::new_v4().to_string(),"payload":self.facts,"before_assets":plan.assets}),
        )?;
        self.checkpoint()?;
        account.progress(self.key, "planning");
        let mut raw = if plan.closed {
            account.ledger.closed_result()?
        } else {
            account.ledger.initial_execution(self.key, positions)?;
            let result = algorithm.drive(&account.risk, self.control.deadline())?;
            account.progress(self.key, "settling");
            result
        };
        let status = raw["status"]
            .as_str()
            .ok_or_else(|| Error::invalid("缺少执行状态"))?
            .to_string();
        raw["execution_kind"] = self.row["kind"].clone();
        raw["broker_type"] = json!(account.broker_type);
        raw["execution_time"] = json!(self.control.elapsed());
        raw["success"] = json!(conclusion::success(&status));
        raw["outcome"] = json!(conclusion::outcome_from_status(&status)
            .ok_or_else(|| Error::invalid("无效执行状态"))?);
        let fields = if self.facts["server_notification"] == true {
            account.notification(&self.facts, notification, &raw["account_assets"])
        } else {
            Value::Null
        };
        let request = json!({"account_id":account.account_id,"execution_id":self.key,"created_at":account.clock.now(),"raw_result":raw});
        let staged = axile_storage::stage_execution(&account.path, request)?;
        Ok((
            json!({"account_id":account.account_id,"execution_id":self.key,
            "staged_id":staged["record_id"],"notification":fields}),
            staged["status"].as_str().unwrap().to_owned(),
        ))
    }
}

pub(in crate::runtime) fn normalize(raw: &Value, long: f64, short: f64, precision: f64) -> Value {
    let mut targets = raw["targets"].clone();
    if raw["mode"] == "weight" {
        for value in targets.as_object_mut().unwrap().values_mut() {
            let weight = value.as_f64().unwrap();
            let scaled = weight * if weight > 0. { long } else { short };
            let amount = (scaled / precision).round_ties_even() * precision;
            *value = json!(format!("{amount:.6}").parse::<f64>().unwrap());
        }
    }
    targets
}

impl Account {
    pub(in crate::runtime) fn leverages(&self, config: &Value) -> (f64, f64) {
        let defaults = &self.settings["brokers"][&self.broker_type]["defaults"];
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
        let default =
            &self.settings["brokers"][&self.broker_type]["defaults"]["empty_positions_algorithm"];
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

    fn notification(&self, facts: &Value, snapshot: Value, assets: &Value) -> Value {
        let mut inputs = json!({});
        for name in [
            "broker_type",
            "curr_target",
            "target_mode",
            "last_target",
            "algorithm",
            "symbol_algorithms",
            "product_algorithms",
            "trade_rules",
            "futures_close_policy",
            "forbidden_symbols",
            "risk_symbols",
            "execution_timeout",
            "feishu_account",
        ] {
            if let Some(value) = facts.get(name) {
                inputs[name] = value.clone();
            }
        }
        let mut current = self
            .ledger
            .notification_assets(assets, &snapshot)
            .unwrap_or_else(|_| assets.clone());
        if let Some(data) = current.as_object_mut() {
            data.remove("raw");
            for position in data
                .get_mut("positions")
                .and_then(Value::as_array_mut)
                .into_iter()
                .flatten()
            {
                if let Some(row) = position.as_object_mut() {
                    row.remove("raw");
                }
            }
        }
        json!({"inputs":inputs,"assets":current,"now":self.clock.now(),"account_mark":self.sdk.account_mark().unwrap_or_default()})
    }
}
