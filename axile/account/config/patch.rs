//! 只接受客户端字段。配置版本来自本实例，插件只接收自身负责的变更。
#[cfg(feature = "python")]
use super::super::codec::payload;
use super::super::schedule::Cron;
use super::{Error, Result};
use crate::futures_close::FuturesClosePolicy;
#[cfg(feature = "python")]
use axile_storage::python::json_to_py;
#[cfg(feature = "python")]
use pyo3::prelude::*;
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

fn validate(data: &mut Map<String, Value>, current: &Value, mut futures: bool) -> Result<Value> {
    let mut plugins = json!({});
    let controls = data.contains_key("forbidden_symbols") || data.contains_key("risk_symbols");
    if let Some(broker) = data.get_mut("broker_type") {
        let name = broker
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| Error::invalid("交易接口标识必须是非空字符串"))?;
        let name = name.to_lowercase();
        if controls && current["broker_type"] != name {
            let plugin = crate::broker_registry::resolve(&name)?;
            futures = crate::instrument::is_domestic_future(
                plugin.manifest["instrument_kind"].as_str().unwrap(),
            );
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
            "account_config" => value.is_object(),
            "market"
            | "broker_type"
            | "broker_options"
            | "algorithm"
            | "empty_positions_algorithm"
            | "algorithm_schedule"
            | "product_algorithms" => {
                plugins[key] = value.take();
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

#[cfg(feature = "python")]
fn plugins(current: &Value, data: &mut Map<String, Value>, fields: Value) -> Result<()> {
    Python::attach(|py| -> PyResult<()> {
        let module = py.import("axile.shared.account_config")?;
        if !fields.as_object().unwrap().is_empty() {
            let settings = py_settings(current);
            let mut normalized = payload(&module.call_method1(
                "validate_trading_plugins",
                (json_to_py(py, &settings)?, json_to_py(py, &fields)?),
            )?)?;
            data.append(normalized.as_object_mut().unwrap());
        }
        if data.contains_key("account_config")
            || data.contains_key("broker_type")
            || data.contains_key("market")
        {
            let broker = data.get("broker_type").unwrap_or(&current["broker_type"]);
            let market = data.get("market").unwrap_or(&current["market"]);
            let submitted = data.contains_key("account_config");
            let mut config = data
                .get("account_config")
                .cloned()
                .unwrap_or_else(|| json!({}));
            if broker == &current["broker_type"] {
                for (key, value) in current["account_config"].as_object().unwrap() {
                    config
                        .as_object_mut()
                        .unwrap()
                        .entry(key)
                        .or_insert_with(|| value.clone());
                }
            }
            let call = module.call_method1(
                "validate_broker_account_config",
                (
                    broker.as_str().unwrap(),
                    json_to_py(py, &config)?,
                    market.as_str().unwrap(),
                    submitted,
                ),
            )?;
            let validated = py.import("asyncio")?.call_method1("run", (call,))?;
            if submitted || data.contains_key("broker_type") {
                data.insert("account_config".into(), payload(&validated)?);
            }
        }
        Ok(())
    })?;
    Ok(())
}

#[cfg(feature = "python")]
fn py_settings(current: &Value) -> Value {
    let mut settings = json!({});
    for key in [
        "broker_type",
        "market",
        "broker_options",
        "algorithm",
        "empty_positions_algorithm",
        "algorithm_schedule",
        "product_algorithms",
    ] {
        settings[key] = current[key].clone();
    }
    settings
}

pub(super) fn prepare(current: &Value, patch: &mut Value, futures: bool) -> Result<bool> {
    let data = patch
        .as_object_mut()
        .ok_or_else(|| Error::invalid("配置必须是对象"))?;
    let fields = validate(data, current, futures)?;
    let has_plugins =
        !fields.as_object().unwrap().is_empty() || data.contains_key("account_config");
    let dependent = has_plugins
        || [
            "account_control_preset",
            "feishu_key",
            "forbidden_symbols",
            "risk_symbols",
        ]
        .iter()
        .any(|k| data.contains_key(*k));
    if has_plugins {
        #[cfg(feature = "python")]
        plugins(current, data, fields)?;
        #[cfg(not(feature = "python"))]
        return Err(Error::unsupported("插件表单校验需要管理服务"));
    }
    if data.get("portfolio_id") == Some(&json!(-1)) {
        data.insert("portfolio_id".into(), Value::Null);
    }
    #[cfg(not(feature = "python"))]
    if data.contains_key("execution_notification_code") || data.contains_key("feishu_key") {
        return Err(Error::unsupported("通知函数配置需要 Python"));
    }
    #[cfg(feature = "python")]
    if let Some(code) = data.get_mut("execution_notification_code") {
        if let Some(text) = code.as_str().filter(|s| !s.trim().is_empty()) {
            Python::attach(|py| -> PyResult<()> {
                py.import("axile.shared.notification_function")?
                    .call_method1("validate_notification_function", (text,))?;
                Ok(())
            })?;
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
        let code = Python::attach(|py| {
            py.import("axile.shared.default_account_notification")?
                .getattr("DEFAULT_ACCOUNT_NOTIFICATION_CODE")?
                .extract::<String>()
        })?;
        data.insert("execution_notification_code".into(), code.into());
    }
    Ok(dependent)
}
