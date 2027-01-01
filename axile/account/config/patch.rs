//! 只接受客户端字段。配置版本来自本实例，插件只接收自身负责的变更。
use super::super::schedule::{validate_algorithm_schedule, Cron};
use super::{Error, Result};
use crate::{
    broker_registry, futures_close::FuturesClosePolicy, runtime::execution::driver::Forms,
};
use serde_json::{json, Map, Value};

fn close_policy(value: &mut Value) -> Result<()> {
    let fields = value
        .as_object()
        .ok_or_else(|| Error::invalid("平仓规则必须是对象"))?;
    if fields.keys().any(|k| {
        !matches!(
            k.as_str(),
            "mode" | "fallback" | "overrides" | "avoid_close_today"
        )
    }) || fields.get("mode").is_some_and(|v| v != "rules")
    {
        return Err(Error::invalid("无效的平仓规则"));
    }
    let mut policy: FuturesClosePolicy = serde_json::from_value(value.take())?;
    let valid = |s: &str| matches!(s, "yesterday_first" | "today_first");
    if !valid(&policy.fallback) || policy.overrides.len() > 200 {
        return Err(Error::invalid("无效的平仓优先级或覆盖数量"));
    }
    for (key, priority) in std::mem::take(&mut policy.overrides) {
        if key.is_empty() || !key.bytes().all(|b| b.is_ascii_alphabetic()) || !valid(&priority) {
            return Err(Error::invalid("平仓规则必须使用字母品种代码和有效优先级"));
        }
        if policy
            .overrides
            .insert(key.to_ascii_uppercase(), priority.clone())
            .is_some_and(|p| p != priority)
        {
            return Err(Error::invalid("品种规则重复且冲突"));
        }
    }
    let products = &mut policy.avoid_close_today;
    for product in products.iter_mut() {
        product.make_ascii_uppercase();
        if !crate::futures_close::LOCK_PRODUCTS.contains(&product.as_str()) {
            return Err(Error::invalid("无效的锁今品种"));
        }
    }
    products.sort();
    products.dedup();
    *value = json!({"mode":"rules","fallback":policy.fallback,"overrides":policy.overrides,"avoid_close_today":products});
    Ok(())
}

fn symbols(value: &mut Value, old: &Value, futures: bool) -> Result<()> {
    if value.is_null() {
        return Ok(());
    }
    let mut codes: Vec<String> = serde_json::from_value(value.take())?;
    if futures {
        static PRODUCT: std::sync::LazyLock<regex::Regex> =
            std::sync::LazyLock::new(|| regex::Regex::new(r"^(?:[A-Za-z]+\.)?[A-Za-z]+$").unwrap());
        let existing: std::collections::HashSet<_> = old
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        for code in &mut codes {
            // 已保存的合约必须保持原范围，新增项只允许品种。
            if existing.contains(code.as_str()) {
                continue;
            }
            if code.len() > 80 || !PRODUCT.is_match(code.trim()) {
                return Err(Error::invalid(format!(
                    "品种代码格式不符合交易接口: {code}"
                )));
            }
            *code = axile_accounting::engine::futures_scope(code)
                .ok_or_else(|| Error::invalid(format!("期货品种未知或交易所不明确: {code}")))?;
        }
        let mut seen = std::collections::HashSet::new();
        codes.retain(|code| seen.insert(code.clone()));
    }
    *value = json!(codes);
    Ok(())
}

const ALGORITHMS: &[&str] = &[
    "algorithm",
    "empty_positions_algorithm",
    "algorithm_schedule",
    "product_algorithms",
];

fn validate(data: &mut Map<String, Value>, current: &Value, mut futures: bool) -> Result<()> {
    let controls = data.contains_key("forbidden_symbols") || data.contains_key("risk_symbols");
    if let Some(broker) = data.get_mut("broker_type") {
        let name = broker
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| Error::invalid("交易接口标识必须是非空字符串"))?;
        let name = name.to_lowercase();
        if controls && current["broker_type"] != name {
            futures = crate::broker_registry::product_controls(&name)?;
        }
        *broker = name.into();
    }
    let cron = data.contains_key("cron_expr");
    for (key, value) in data {
        let valid = match key.as_str() {
            "name" | "brokerage" | "account_control_preset" => value.is_string(),
            "remark" | "feishu_key" | "execution_notification_code" => {
                value.is_null() || value.is_string()
            }
            "is_started" | "replay_recording_enabled" => value.is_boolean(),
            "execution_timeout" | "clear_timeout" => value.as_i64().is_some_and(|n| n > 0),
            "write_empty_record" | "portfolio_id" => value.is_null() || value.is_i64(),
            "decision" => {
                let decision = axile_storage::resident::Decision::parse(value)
                    .map_err(|e| Error::invalid(e.to_string()))?;
                *value = json!(decision);
                continue;
            }
            "trade_rules" => value.is_null() || value.is_object(),
            "backtest_fee_rate" => value.as_f64().is_some_and(|n| (0.0..1.0).contains(&n)),
            "weight_precision" => {
                axile_storage::account::validate_weight_precision(value).map_err(Error::invalid)?;
                continue;
            }
            "long_leverage" | "short_leverage" => {
                value.is_null() || value.as_f64().is_some_and(|n| (0.0..=125.0).contains(&n))
            }
            "cron_expr" => {
                Cron::parse(
                    value
                        .as_str()
                        .ok_or_else(|| Error::invalid("Cron 必须是字符串"))?,
                )?;
                continue;
            }
            "supplement" if !value.is_null() => {
                if !cron {
                    return Err(Error::invalid("启用或修改补发时必须同时提交基础 cron_expr"));
                }
                value.as_object().is_some_and(|v| v.len() == 2)
                    && matches!(value["count"].as_i64(), Some(1..=10))
                    && matches!(value["interval_minutes"].as_i64(), Some(1..=60))
            }
            "futures_close_policy" => {
                close_policy(value)?;
                continue;
            }
            "supplement" | "account_control_override" => continue, // 控制规则在写库事务中解析。
            "forbidden_symbols" | "risk_symbols" => {
                symbols(value, &current[key], futures)?;
                continue;
            }
            "broker_type" => continue, // 上方已规范化接口标识。
            "market" => value.is_string(),
            "account_config" | "broker_options" | "algorithm" | "product_algorithms" => {
                value.is_object()
            }
            "empty_positions_algorithm" => value.is_null() || value.is_object(),
            "algorithm_schedule" => value.is_array(),
            _ => return Err(Error::invalid(format!("未知的账户字段 {key}"))),
        };
        if !valid {
            return Err(Error::invalid(format!("{key} 的类型或取值无效")));
        }
    }
    Ok(())
}

fn scheduled_algorithms(rules: &Value, label: &str, checks: &mut Vec<Value>) -> Result<()> {
    let rules = rules
        .as_array()
        .ok_or_else(|| Error::invalid("算法时段必须是数组"))?;
    validate_algorithm_schedule(rules)?;
    checks.extend(rules.iter().map(|r| json!([label, r["algorithm"]])));
    Ok(())
}

/// 创建、复制和编辑共享配置边界。算法只接收受影响的参数与委托模型。
fn prepare_plugins(current: &Value, data: &mut Map<String, Value>) -> Result<Option<Value>> {
    let changed = data.contains_key("broker_type") || data.contains_key("market");
    let field = |key: &str| {
        data.get(key)
            .unwrap_or(&current[key])
            .as_str()
            .unwrap()
            .to_owned()
    };
    let broker = field("broker_type");
    let market = field("market");
    if changed || data.contains_key("account_config") {
        let mut config = if current["broker_type"] == broker {
            current["account_config"].clone()
        } else {
            json!({})
        };
        if let Some(mut input) = data.remove("account_config") {
            config
                .as_object_mut()
                .ok_or_else(|| Error::invalid("账户配置必须是对象"))?
                .append(input.as_object_mut().unwrap());
        }
        let normalized = broker_registry::validate_config(&broker, Some(&market), &config)?;
        data.insert("account_config".into(), normalized);
    }
    if changed || data.contains_key("broker_options") {
        let mut options = data
            .remove("broker_options")
            .unwrap_or_else(|| current["broker_options"].clone());
        broker_registry::validate_schedule(&broker, &market, &mut options)?;
        data.insert("broker_options".into(), options);
    }
    let restoring = current["decision"]["mode"] == "strategy"
        && data
            .get("decision")
            .is_some_and(|d| d["mode"] == "portfolio");
    prepare_algorithms(&broker, &market, changed || restoring, current, data)
}

fn prepare_algorithms(
    broker: &str,
    market: &str,
    changed: bool,
    current: &Value,
    data: &mut Map<String, Value>,
) -> Result<Option<Value>> {
    if !changed && !ALGORITHMS.iter().any(|&k| data.contains_key(k)) {
        return Ok(None);
    }
    let strategy = data.get("decision").unwrap_or(&current["decision"])["mode"] == "strategy";
    let affected = |key: &str| {
        if strategy && key != "empty_positions_algorithm" {
            return None;
        }
        data.get(key)
            .or_else(|| current.get(key).filter(|_| changed))
    };
    let mut checks = Vec::new();
    for (key, label) in [
        ("algorithm", "下单算法"),
        ("empty_positions_algorithm", "清仓算法"),
    ] {
        if let Some(config) = affected(key).filter(|c| !c.is_null()) {
            checks.push(json!([label, config]));
        }
    }
    if let Some(rules) = affected("algorithm_schedule") {
        scheduled_algorithms(rules, "时段算法", &mut checks)?;
    }
    let products = affected("product_algorithms").and_then(Value::as_object);
    let codes = products
        .map(|p| p.keys().cloned().collect())
        .unwrap_or_default();
    let (model, keys) = broker_registry::algorithm_context(broker, market, codes)?;
    if let Some(profiles) = products {
        let mut normalized = Map::new();
        for (key, profile) in keys.into_iter().zip(profiles.values()) {
            let mut fields = profile
                .as_object()
                .ok_or_else(|| Error::invalid("品种配置必须是对象"))?
                .clone();
            if fields
                .keys()
                .any(|k| !matches!(k.as_str(), "algorithm" | "algorithm_schedule"))
            {
                return Err(Error::invalid(format!("{key} 的算法配置包含未知字段")));
            }
            let algorithm = fields
                .get_mut("algorithm")
                .filter(|a| a.is_object())
                .ok_or_else(|| Error::invalid(format!("{key} 必须配置默认算法")))?;
            if algorithm["params"].is_null() {
                algorithm["params"] = json!({});
            }
            checks.push(json!([format!("{key} 默认算法"), algorithm]));
            let rules = fields
                .entry("algorithm_schedule")
                .or_insert_with(|| json!([]));
            scheduled_algorithms(rules, &format!("{key} 时段算法"), &mut checks)?;
            normalized.insert(key, Value::Object(fields));
        }
        if data.contains_key("product_algorithms") {
            data.insert("product_algorithms".into(), Value::Object(normalized));
        }
    }
    for check in &checks {
        crate::runtime::execution::planning::across_breaks(&check[1])?;
    }
    Ok(Some(
        json!({"broker_type":broker,"order_param_model":model,"algorithms":checks}),
    ))
}

pub(super) fn prepare(
    forms: Option<&Forms>,
    current: &Value,
    patch: &mut Value,
    futures: bool,
) -> Result<bool> {
    let data = patch
        .as_object_mut()
        .ok_or_else(|| Error::invalid("配置必须是对象"))?;
    validate(data, current, futures)?;
    if [
        "decision",
        "portfolio_id",
        "broker_type",
        "market",
        "is_started",
    ]
    .iter()
    .any(|k| data.contains_key(*k))
    {
        crate::runtime::plugins::validate_config(data, current)?;
    }
    let has_plugins = current["decision"]["mode"] == "strategy"
        && data
            .get("decision")
            .is_some_and(|d| d["mode"] == "portfolio")
        || ["market", "broker_type", "account_config", "broker_options"]
            .iter()
            .chain(ALGORITHMS)
            .any(|&k| data.contains_key(k));
    let dependent = has_plugins
        || data.contains_key("decision")
        || data.contains_key("portfolio_id")
        || [
            "account_control_preset",
            "feishu_key",
            "forbidden_symbols",
            "risk_symbols",
        ]
        .iter()
        .any(|k| data.contains_key(*k));
    if has_plugins {
        if let Some(input) = prepare_plugins(current, data)? {
            let forms = forms.ok_or_else(|| Error::unsupported("算法校验需要管理服务"))?;
            (forms.algorithms)(&input)?;
        }
    }
    if let Some(code) = data.get_mut("execution_notification_code") {
        if let Some(text) = code.as_str().filter(|s| !s.trim().is_empty()) {
            let forms = forms.ok_or_else(|| Error::unsupported("通知校验需要管理服务"))?;
            (forms.notification)(text)?;
        } else {
            *code = Value::Null;
        }
    } else if data
        .get("feishu_key")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty())
        && ["feishu_key", "execution_notification_code"]
            .iter()
            .all(|k| current[*k].as_str().unwrap_or_default().is_empty())
    {
        let forms = forms.ok_or_else(|| Error::unsupported("默认通知需要管理服务"))?;
        data.insert(
            "execution_notification_code".into(),
            forms.default_notification.clone().into(),
        );
    }
    Ok(dependent)
}

/// 创建和复制沿用编辑入口的字段约束。只把需要插件解释的字段交给账户进程。
pub fn prepare_creation(
    account: &mut Value,
    replay: bool,
    copy: bool,
    default_notification: &str,
) -> Result<Value> {
    let data = account
        .as_object_mut()
        .ok_or_else(|| Error::invalid("账户配置必须是对象"))?;
    if data
        .get("decision")
        .is_some_and(|d| d["mode"] == "strategy")
    {
        data.entry("algorithm")
            .or_insert(json!({"method":"SINGLE-MAKER","params":{}}));
        data.entry("cron_expr").or_insert(json!(""));
        data.entry("weight_precision").or_insert(json!(0.01));
        data.entry("long_leverage").or_insert(json!(1.0));
        data.entry("short_leverage").or_insert(json!(1.0));
    }
    for key in [
        "name",
        "market",
        "broker_type",
        "account_control_preset",
        "account_config",
        "is_started",
        "cron_expr",
        "remark",
        "brokerage",
        "weight_precision",
        "algorithm",
        "trade_rules",
        "forbidden_symbols",
        "risk_symbols",
        "feishu_key",
    ] {
        if !data.contains_key(key) {
            return Err(Error::invalid(format!("缺少账户字段 {key}")));
        }
    }
    let initial = data.remove("initial_deposit").unwrap_or_default();
    for (key, value) in [
        ("backtest_fee_rate", json!(0.0)),
        ("broker_options", json!({})),
        (
            "decision",
            json!(axile_storage::resident::Decision::default()),
        ),
        ("algorithm_schedule", json!([])),
        ("product_algorithms", json!({})),
        ("empty_positions_algorithm", Value::Null),
        ("futures_close_policy", json!({})),
        ("execution_timeout", json!(180)),
        ("clear_timeout", json!(120)),
        ("replay_recording_enabled", json!(false)),
    ] {
        data.entry(key).or_insert(value);
    }
    let current = if copy {
        json!({
            "broker_type": data["broker_type"], "risk_symbols": data["risk_symbols"],
            "forbidden_symbols": data["forbidden_symbols"]
        })
    } else {
        Value::Null
    };
    validate(data, &current, false)?;
    crate::runtime::plugins::validate_config(data, &current)?;
    if !initial.is_null() {
        if data["broker_type"] != "rebalance_signal"
            || initial["direction"] != "deposit"
            || !initial.as_object().is_some_and(|m| {
                m.keys()
                    .all(|k| matches!(k.as_str(), "direction" | "amount" | "occurred_at" | "note"))
            })
        {
            return Err(Error::invalid("首次入金只用于创建调仓信号账户"));
        }
        data.insert("initial_deposit".into(), initial);
    }
    if replay {
        return Ok(Value::Null);
    }
    let algorithms = prepare_plugins(&Value::Null, data)?.unwrap();
    if data["broker_type"] == "rebalance_signal" {
        crate::runtime::signal::validate_sources(
            &data["account_config"],
            data["market"].as_str().unwrap(),
        )?;
    }
    if !copy {
        let code = "execution_notification_code";
        if let Some(value) = data.get_mut(code) {
            if !value.as_str().is_some_and(|s| !s.trim().is_empty()) {
                *value = Value::Null;
            }
        } else if data["feishu_key"].as_str().is_some_and(|s| !s.is_empty()) {
            data.insert(code.into(), json!(default_notification));
        }
    }
    Ok(algorithms)
}
