//! 只接受客户端字段。配置版本来自本实例，插件只接收自身负责的变更。
use super::super::schedule::Cron;
use super::{Error, Result};
use crate::futures_close::FuturesClosePolicy;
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
        if !matches!(product.as_str(), "IC" | "IF" | "IH" | "IM") {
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

const PLUGIN_FIELDS: &[&str] = &[
    "market",
    "broker_type",
    "broker_options",
    "algorithm",
    "empty_positions_algorithm",
    "algorithm_schedule",
    "product_algorithms",
];

fn validate(
    data: &mut Map<String, Value>,
    current: &Value,
    mut futures: bool,
) -> Result<Map<String, Value>> {
    let mut plugins = Map::new();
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
            "trade_rules" => value.is_null() || value.is_object(),
            "backtest_fee_rate" => value.as_f64().is_some_and(|n| (0.0..1.0).contains(&n)),
            "backtest_weight_type" => value == "cs",
            "weight_precision" => value
                .as_f64()
                .is_some_and(|n| n > 0.0 && n.log10().fract() == 0.0),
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
            "account_config" if !value.is_object() => false,
            "account_config" => {
                plugins.insert(key.clone(), value.take());
                continue;
            }
            field if PLUGIN_FIELDS.contains(&field) => {
                plugins.insert(key.clone(), value.take());
                continue;
            }
            _ => return Err(Error::invalid(format!("未知的账户字段 {key}"))),
        };
        if !valid {
            return Err(Error::invalid(format!("{key} 的类型或取值无效")));
        }
    }
    Ok(plugins)
}

use crate::runtime::execution::driver::Forms;
fn plugins(
    forms: Option<&Forms>,
    current: &Value,
    data: &mut Map<String, Value>,
    mut fields: Map<String, Value>,
) -> Result<()> {
    let mut settings = json!({});
    for &key in PLUGIN_FIELDS {
        settings[key] = current[key].clone();
    }
    if ["account_config", "market", "broker_type"]
        .iter()
        .any(|&k| fields.contains_key(k))
    {
        let id = fields.get("broker_type").unwrap_or(&current["broker_type"]);
        let market = fields.get("market").unwrap_or(&current["market"]);
        let mut config = if id == &current["broker_type"] {
            current["account_config"].clone()
        } else {
            json!({})
        };
        if let Some(submitted) = fields.get("account_config").and_then(Value::as_object) {
            config
                .as_object_mut()
                .ok_or_else(|| Error::invalid("账户配置必须是对象"))?
                .extend(submitted.clone());
        }
        match crate::broker_registry::validate_config(
            id.as_str()
                .ok_or_else(|| Error::invalid("交易接口标识无效"))?,
            market.as_str(),
            &config,
        )? {
            Some(normalized) => {
                if fields.remove("account_config").is_some() || fields.contains_key("broker_type") {
                    data.insert("account_config".into(), normalized);
                }
                if fields.is_empty() {
                    return Ok(());
                }
            }
            None => settings["account_config"] = config,
        }
    }
    let forms = forms.ok_or_else(|| Error::unsupported("插件表单校验需要管理服务"))?;
    let mut normalized = (forms.validate)(&settings, &Value::Object(fields))?;
    data.append(normalized.as_object_mut().unwrap());
    Ok(())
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
    let fields = validate(data, current, futures)?;
    let has_plugins = !fields.is_empty();
    let dependent = has_plugins
        || [
            "account_control_preset",
            "feishu_key",
            "forbidden_symbols",
            "risk_symbols",
        ]
        .iter()
        .any(|k| data.contains_key(*k));
    if data.get("portfolio_id") == Some(&json!(-1)) {
        data.insert("portfolio_id".into(), Value::Null);
    }
    if has_plugins {
        plugins(forms, current, data, fields)?;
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
    path: &str,
    account: &mut Value,
    replay: bool,
    copy: bool,
    default_notification: &str,
) -> Result<Value> {
    let data = account
        .as_object_mut()
        .ok_or_else(|| Error::invalid("账户配置必须是对象"))?;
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
        ("backtest_weight_type", json!("cs")),
        ("backtest_fee_rate", json!(0.0)),
        ("broker_options", json!({})),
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
        json!({"broker_type":data["broker_type"],"risk_symbols":data["risk_symbols"],"forbidden_symbols":data["forbidden_symbols"]})
    } else {
        Value::Null
    };
    let mut fields = validate(data, &current, false)?;
    if !fields["market"].is_string() || !fields["algorithm"].is_object() {
        return Err(Error::invalid("market 必须是字符串，algorithm 必须是对象"));
    }
    if !initial.is_null() {
        if fields["broker_type"] != "rebalance_signal"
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
    let broker = fields["broker_type"].as_str().unwrap();
    if let Some(config) = crate::broker_registry::validate_config(
        broker,
        fields["market"].as_str(),
        &fields["account_config"],
    )? {
        if broker == "rebalance_signal" {
            crate::runtime::signal::validate_sources(
                path,
                &config,
                fields["market"].as_str().unwrap(),
            )?;
        }
        fields.remove("account_config");
        data.insert("account_config".into(), config);
    }
    if !copy {
        let code = "execution_notification_code";
        if let Some(value) = data.get_mut(code) {
            if value.as_str().is_some_and(|s| !s.trim().is_empty()) {
                fields.insert(code.into(), value.clone());
            } else {
                *value = Value::Null;
            }
        } else if data["feishu_key"].as_str().is_some_and(|s| !s.is_empty()) {
            data.insert(code.into(), json!(default_notification));
        }
    }
    Ok(Value::Object(fields))
}
