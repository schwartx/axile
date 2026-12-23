//! Native plugins own the form rules. Saving credentials never opens a session.
use super::{catalog, ctp_profile, Error, Result};
use serde_json::{Map, Value};

/// None delegates to an adapter's own account model.
pub fn validate_config(id: &str, market: Option<&str>, config: &Value) -> Result<Option<Value>> {
    let ctp;
    let manifest = match catalog()?.get(id) {
        // Older SDK installations have the same form but lack credential limits.
        entry if id == "ctp" && entry.is_none_or(|p| p.metadata["config_patterns"].is_null()) => {
            ctp = ctp_profile()?;
            &ctp
        }
        Some(p) if p.metadata["adapter"].is_null() => &p.metadata,
        _ => {
            // 只有适配器确认支持的接口才能把账户配置交给它。
            super::resolve(id)?;
            return Ok(None);
        }
    };
    if id == "rebalance_signal" {
        return super::local::validate(config, market).map(Some);
    }
    let descriptor = &manifest["descriptor"];
    if let Some(expected) = descriptor["market"]["id"].as_str() {
        if market.is_some_and(|m| m != expected) {
            return Err(Error::invalid(format!(
                "账户市场与交易接口不匹配，应为 {expected}"
            )));
        }
    }
    validate_fields(manifest, config, None).map(Some)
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
