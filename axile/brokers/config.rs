//! Native plugins own the form rules. Saving credentials never opens a session.
use super::{catalog, ctp_profile, Error, Result};
use serde_json::{json, Map, Value};

fn profile(
    id: &str,
) -> Result<(
    std::borrow::Cow<'static, Value>,
    Option<&'static super::Installation>,
)> {
    if id == "ctp"
        && catalog()?
            .get(id)
            .is_none_or(|p| p.metadata["config_patterns"].is_null())
    {
        return Ok((std::borrow::Cow::Owned(ctp_profile()?), None));
    }
    let plugin = super::resolve(id)?;
    let adapter = plugin.adapter().map(|_| plugin.installation);
    Ok((plugin.manifest, adapter))
}

pub fn profile_manifest(id: &str) -> Result<std::borrow::Cow<'static, Value>> {
    profile(id).map(|(manifest, _)| manifest)
}

pub fn account_fields(id: &str) -> Result<Vec<Value>> {
    let manifest = profile_manifest(id)?;
    Ok(super::form_fields(&manifest["descriptor"], true))
}

pub fn validate_config(id: &str, market: Option<&str>, config: &Value) -> Result<Value> {
    let (manifest, adapter) = profile(id)?;
    if manifest["supports_trading"] == false {
        return Err(Error::invalid(format!("交易接口 {id} 仅提供行情")));
    }
    if let Some(expected) = manifest["descriptor"]["market"]["id"].as_str() {
        if market.is_some_and(|m| m != expected) {
            return Err(Error::invalid(format!(
                "账户市场与交易接口不匹配，应为 {expected}"
            )));
        }
    }
    if let Some(p) = adapter {
        return p.request(
            "validate_config",
            &json!({"broker_type":id, "account_config":config}),
        );
    }
    if id == "rebalance_signal" {
        return super::local::validate(config, market);
    }
    validate_fields(&manifest, config, None)
}

pub fn validate_schedule(target: &str, market: &str, options: &mut Value) -> Result<()> {
    for (id, settings) in options
        .as_object_mut()
        .ok_or_else(|| Error::invalid("broker_options 必须是对象"))?
    {
        let plugin = super::resolve(id)?;
        if plugin.adapter().is_none() {
            return Err(Error::invalid(format!("交易接口 {id} 不支持专属调度配置")));
        }
        *settings = plugin.installation.request(
            "validate_schedule",
            &json!({
                "broker_type":id, "target":target, "market":market, "settings":settings
            }),
        )?;
    }
    Ok(())
}

/// 根据交易接口声明校验品种键，算法本身只需关心委托模型。
pub fn algorithm_context(
    id: &str,
    market: &str,
    codes: Vec<String>,
) -> Result<(Option<String>, Vec<String>)> {
    let (manifest, adapter) = profile(id)?;
    let model = if id == "rebalance_signal" {
        Some(if market == "cn_stock" {
            "directional"
        } else {
            "position_side"
        })
    } else {
        manifest["order_param_model"].as_str()
    }
    .map(str::to_owned);
    if codes.is_empty() {
        return Ok((model, codes));
    }
    let pattern = manifest["descriptor"]["algorithm_scope"]["pattern"]
        .as_str()
        .ok_or_else(|| Error::invalid("交易接口未声明品种算法代码格式"))?;
    let re = regex::Regex::new(&format!("(?i)^(?:{pattern})$"))
        .map_err(|_| Error::invalid("品种算法代码规则无效"))?;
    for code in &codes {
        if code.chars().count() > 80 || !re.is_match(code.trim()) {
            return Err(Error::invalid(format!(
                "品种代码格式不符合交易接口: {code}"
            )));
        }
    }
    let keys =
        if let Some(adapter) = adapter.filter(|_| manifest["custom_algorithm_scopes"] == true) {
            let keys: Vec<String> = serde_json::from_value(adapter.request(
                "algorithm_scopes",
                &json!({"broker_type":id, "codes":codes}),
            )?)?;
            if keys.len() != codes.len() {
                return Err(Error::invalid("品种算法代码数量不符"));
            }
            keys
        } else {
            standard_scopes(&manifest, codes)?
        };
    let mut seen = std::collections::HashSet::new();
    for key in &keys {
        if !seen.insert(key) {
            return Err(Error::invalid(format!("品种算法配置重复: {key}")));
        }
    }
    Ok((model, keys))
}

fn standard_scopes(manifest: &Value, codes: Vec<String>) -> Result<Vec<String>> {
    let futures =
        crate::instrument::is_domestic_future(manifest["instrument_kind"].as_str().unwrap());
    codes
        .into_iter()
        .map(|code| {
            if futures {
                axile_accounting::engine::futures_scope(&code)
                    .ok_or_else(|| Error::invalid(format!("期货品种未知或交易所不明确: {code}")))
            } else if manifest["uppercase_symbols"] == true {
                Ok(code.trim().to_ascii_uppercase())
            } else {
                Ok(code)
            }
        })
        .collect()
}

/// An anonymous feed needs only md_front. A linked feed requires all market credentials.
pub fn ctp_market_config(config: &Value) -> Result<Value> {
    let manifest = ctp_profile()?;
    let market = manifest["market_fields"].as_array().unwrap();
    let anonymous = config
        .as_object()
        .is_some_and(|m| m.len() == 1 && m.contains_key("md_front"));
    let front = [Value::from("md_front")];
    let keys = if anonymous {
        front.as_slice()
    } else {
        market.as_slice()
    };
    let mut result = validate_fields(&manifest, config, Some(keys))?;
    if anonymous {
        for name in market {
            if name != "md_front" {
                result[name.as_str().unwrap()] = Value::from("");
            }
        }
    }
    Ok(result)
}

/// 所有插件的表单使用相同的展示和约束语义。
pub(super) fn validate_field_definition(field: &Value) -> Result<()> {
    let endpoint = &field["constraints"]["endpoint"];
    let number = &field["constraints"]["number"];
    let kind = &field["kind"];
    if kind != "select"
        && field["presentation"]
            .as_str()
            .is_some_and(|p| p != "segmented")
    {
        return Err(Error::invalid("非默认展示模式只能用于 select 字段"));
    }
    if kind != "endpoint" && (!endpoint.is_null() || !field["clipboard"].is_null()) {
        return Err(Error::invalid("地址约束和剪贴板设置只能用于 endpoint 字段"));
    }
    let schemes = endpoint["allowed_schemes"]
        .as_array()
        .is_some_and(|s| !s.is_empty());
    if (endpoint["scheme"] == "required" && !schemes)
        || (endpoint["scheme"] == "forbidden" && schemes)
    {
        return Err(Error::invalid("地址协议要求与允许的协议列表冲突"));
    }
    if !number.is_null() && kind != "money" {
        return Err(Error::invalid("数值约束只能用于 money 字段"));
    }
    if !number["gt"].is_null() && !number["gte"].is_null() {
        return Err(Error::invalid("gt 与 gte 不能同时声明"));
    }
    Ok(())
}

fn validate_fields(manifest: &Value, config: &Value, only: Option<&[Value]>) -> Result<Value> {
    let descriptor = &manifest["descriptor"];
    let id = &descriptor["broker_type"];
    let mut input = config
        .as_object()
        .ok_or_else(|| Error::invalid("account_config 必须是对象"))?
        .clone();
    if input.remove("broker_type").is_some_and(|v| &v != id) {
        return Err(Error::invalid("账户配置与交易接口不匹配"));
    }
    let mut output = Map::new();
    let fields = descriptor["account_form"]["fields"]
        .as_array()
        .map_or(&[][..], Vec::as_slice);
    for field in fields {
        if only.is_some_and(|keys| !keys.contains(&field["name"])) {
            continue;
        }
        let key = field["name"]
            .as_str()
            .ok_or_else(|| Error::invalid("账户表单缺少字段名"))?;
        let mut value = input
            .remove(key)
            .unwrap_or_else(|| field["default"].clone());
        if field["required"] == false
            && (value.is_null()
                || (field["kind"] == "endpoint"
                    && value.as_str().is_some_and(|v| v.trim().is_empty())))
        {
            continue;
        }
        if !valid(field, &value) {
            return Err(Error::invalid(format!(
                "account_config: {key} 格式或取值无效"
            )));
        }
        if field["kind"] == "endpoint" {
            if let Value::String(s) = &mut value {
                *s = s.trim().to_owned();
            }
        }
        output.insert(key.into(), value);
    }
    // A plugin may accept non-UI text settings (e.g. CTP product_info).
    if let Some(patterns) = manifest["config_patterns"].as_object() {
        for (key, pattern) in patterns {
            if only.is_none() {
                if let Some(v) = input.remove(key).filter(|v| !v.is_null()) {
                    output.insert(key.clone(), v);
                }
            }
            if let Some(value) = output.get(key) {
                let re = regex::Regex::new(
                    pattern
                        .as_str()
                        .ok_or_else(|| Error::invalid("配置规则必须是字符串"))?,
                )
                .map_err(|_| Error::invalid("交易接口配置规则无效"))?;
                if !value.as_str().is_some_and(|v| re.is_match(v)) {
                    return Err(Error::invalid(format!(
                        "account_config: {key} 格式不正确或超过允许长度"
                    )));
                }
            }
        }
    }
    if !input.is_empty() {
        return Err(Error::invalid("account_config 包含未知字段"));
    }
    for f in fields {
        let condition = &f["visible_when"];
        if let Some(key) = condition["field"].as_str() {
            if output.get(key) != Some(&condition["equals"]) {
                output.remove(f["name"].as_str().unwrap());
            }
        }
    }
    Ok(Value::Object(output))
}

fn valid(field: &Value, v: &Value) -> bool {
    let constraints = &field["constraints"];
    match field["kind"].as_str() {
        Some("money") => {
            let Some(n) = v.as_f64() else {
                return false;
            };
            let bounds = &constraints["number"];
            bounds["gt"].as_f64().is_none_or(|b| n > b)
                && bounds["gte"].as_f64().is_none_or(|b| n >= b)
        }
        Some("boolean") => v.is_boolean(),
        Some("select") => field["options"]
            .as_array()
            .is_some_and(|opts| opts.iter().any(|o| o["value"] == *v)),
        Some("secret" | "identifier" | "endpoint") => {
            let Some(s) = v.as_str() else {
                return false;
            };
            !s.trim().is_empty()
                && !s.bytes().any(|b| b.is_ascii_control())
                && (constraints["endpoint"].is_null()
                    || endpoint(s.trim(), &constraints["endpoint"]))
        }
        _ => v.is_string(),
    }
}

pub(super) fn endpoint(s: &str, rules: &Value) -> bool {
    let scheme = s.split_once("://");
    let rest = if let Some((name, rest)) = scheme {
        if rules["scheme"] == "forbidden"
            || !rules["allowed_schemes"].as_array().is_some_and(|a| {
                a.iter()
                    .any(|v| v.as_str().is_some_and(|x| x.eq_ignore_ascii_case(name)))
            })
        {
            return false;
        }
        rest
    } else if rules["scheme"] == "required" {
        return false;
    } else {
        s
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap();
    if (rules["allow_path"] != true && authority != rest) || authority.ends_with(':') {
        return false;
    }
    let host_port = authority.rsplit('@').next().unwrap();
    let Ok(addr) = host_port.parse::<http::uri::Authority>() else {
        return false;
    };
    let host = addr.host();
    if addr.port_u16().is_none_or(|p| p == 0)
        && (scheme.is_none() || rules["port"] != "optional" || host_port != host)
    {
        return false;
    }
    if let Some(ip) = host.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        return ip.parse::<std::net::Ipv6Addr>().is_ok();
    }
    if host.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
        return host.parse::<std::net::Ipv4Addr>().is_ok();
    }
    host.len() <= 253
        && host.split('.').all(|l| {
            (1..=63).contains(&l.len())
                && !l.starts_with('-')
                && !l.ends_with('-')
                && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}
