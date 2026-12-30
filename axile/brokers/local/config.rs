//! 本地模拟的账户草稿和行情测试共用输入边界。只读取清单，不连接柜台。
use super::{ctp_market_config, resolve, Error, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    #[serde(default)]
    broker_type: Option<String>,
    manual_assets: Assets,
    // 仍需识别旧账户中非空的取数函数并提示迁移。
    #[serde(skip_serializing)]
    account_code: Option<String>,
    #[serde(default = "fee")]
    follow_fee_bps: f64,
    #[serde(default)]
    follow_hedge: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    contract_rules: Option<ContractRules>,
    #[serde(default = "margin")]
    follow_margin_mode: String,
    follow_leverage: Option<u64>,
    #[serde(default)]
    follow_today_first: bool,
    #[serde(default)]
    follow_single_margin: bool,
    quote_source: Source,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ContractRules {
    broker_type: String,
    fee_bps: f64,
    tiers: std::collections::BTreeMap<String, Vec<MarginTier>>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    instruments: std::collections::BTreeMap<String, Instrument>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    overrides: std::collections::BTreeMap<String, ContractOverride>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Instrument {
    tick: f64,
    step: f64,
    minimum: f64,
    maximum: f64,
    notional: f64,
    liquidation: f64,
    bound: f64,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ContractOverride {
    #[serde(skip_serializing_if = "Option::is_none")]
    fee_bps: Option<f64>,
    leverage: u32,
    isolated: bool,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct MarginTier {
    cap: f64,
    rate: f64,
    leverage: u32,
}

impl ContractRules {
    fn validate(&self, leverage: u64) -> Result<()> {
        if !(0.0..=10000.).contains(&self.fee_bps) || self.tiers.is_empty() {
            return Err(Error::invalid("请填写有效的模拟手续费和维持保证金档位"));
        }
        for (symbol, spec) in &self.instruments {
            if !self.tiers.contains_key(symbol)
                || spec.tick <= 0.
                || spec.step <= 0.
                || spec.minimum <= 0.
                || spec.maximum < spec.minimum
                || spec.notional < 0.
                || spec.liquidation < 0.
                || spec.bound <= 0.
            {
                return Err(Error::invalid(format!(
                    "{symbol} 合约交易规则无效，请重新导入"
                )));
            }
        }
        for (symbol, rule) in &self.overrides {
            if symbol == "*"
                || !self.tiers.contains_key(symbol)
                || rule.leverage == 0
                || rule
                    .fee_bps
                    .is_some_and(|fee| !(0.0..=10000.).contains(&fee))
            {
                return Err(Error::invalid(format!("{symbol} 模拟合约参数无效")));
            }
        }
        for (symbol, tiers) in &self.tiers {
            let leverage = self
                .overrides
                .get(symbol)
                .map_or(leverage, |r| u64::from(r.leverage));
            if symbol.trim().is_empty() || symbol.trim() != symbol || tiers.is_empty() {
                return Err(Error::invalid("请填写合约和维持保证金档位"));
            }
            let mut floor = 0.;
            let mut rate = 0.;
            let mut max = u32::MAX;
            for tier in tiers {
                if tier.cap <= floor
                    || tier.rate <= 0.
                    || tier.rate >= 1.
                    || tier.rate < rate
                    || tier.leverage == 0
                    || tier.leverage > max
                {
                    return Err(Error::invalid(format!("{symbol} 维持保证金档位无效")));
                }
                floor = tier.cap;
                rate = tier.rate;
                max = tier.leverage;
            }
            if leverage > u64::from(tiers[0].leverage) {
                return Err(Error::invalid(format!("{symbol} 合约杠杆超过首档上限")));
            }
        }
        Ok(())
    }
}

fn fee() -> f64 {
    5.
}
fn margin() -> String {
    "account".into()
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Assets {
    total_asset: f64,
    available_cash: f64,
    currency: String,
    positions: Option<Vec<Value>>,
}

impl Assets {
    fn validate(&self) -> Result<()> {
        if self.currency.trim().is_empty() {
            return Err(Error::invalid("请指定计价币种"));
        }
        let mut keys = std::collections::HashSet::new();
        for p in self.positions.iter().flatten() {
            let symbol = p["symbol"]
                .as_str()
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| Error::invalid("持仓缺少标的"))?;
            let direction = p["direction"]
                .as_str()
                .filter(|s| matches!(*s, "多头" | "空头"))
                .ok_or_else(|| Error::invalid("持仓方向无效"))?;
            if !keys.insert((symbol, direction)) {
                return Err(Error::invalid("持仓中有重复的标的和方向"));
            }
            if !matches!((p["available_volume"].as_f64(),p["volume"].as_f64()),(Some(a),Some(v)) if a>=0. && a<=v)
            {
                return Err(Error::invalid("持仓必须提供标的和有效数量"));
            }
        }
        Ok(())
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Source {
    kind: String,
    #[serde(default)]
    broker_type: String,
    #[serde(default)]
    token: String,
    #[serde(default = "terminal")]
    connection_mode: String,
    serv_addr: Option<String>,
    terminal_path: Option<String>,
    #[serde(default = "url")]
    url: String,
    #[serde(default)]
    md_front: String,
    #[serde(default)]
    tq_username: String,
    #[serde(default)]
    tq_password: String,
    #[serde(default)]
    code: String,
}
fn terminal() -> String {
    "terminal".into()
}
fn url() -> String {
    "https://api.tushare.pro".into()
}

impl Source {
    fn validate(&mut self, market: Option<&str>) -> Result<()> {
        let valid = |s: &str| !s.trim().is_empty() && !s.chars().any(char::is_control);
        let expected = match self.kind.as_str() {
            "ctp" => {
                ctp_market_config(&json!({"md_front":self.md_front}))?;
                "cn_futures".to_owned()
            }
            "broker" => {
                let plugin = resolve(&self.broker_type)?;
                if plugin.manifest["signal_quotes"] != true {
                    return Err(Error::invalid("该交易接口未提供调仓信号行情"));
                }
                plugin.descriptor()["market"]["id"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned()
            }
            "tushare" => {
                self.token = self.token.trim().to_owned();
                if self.token.is_empty() || self.token.chars().any(char::is_whitespace) {
                    return Err(Error::invalid("请填写有效的 Tushare Token"));
                }
                self.url = self.url.trim().to_owned();
                if !valid(&self.url)
                    || self.url.contains(['@', '?', '#'])
                    || !super::config::endpoint(
                        &self.url,
                        &json!({"scheme":"required","allowed_schemes":["http","https"],"port":"optional","allow_path":true}),
                    )
                {
                    return Err(Error::invalid("Tushare 行情地址无效"));
                }
                "cn_stock".to_owned()
            }
            "tq" => {
                if !valid(&self.tq_username) || !valid(&self.tq_password) {
                    return Err(Error::invalid("请填写有效的天勤账号和密码"));
                }
                "cn_futures".to_owned()
            }
            "gm" => {
                let connection = match self.connection_mode.as_str() {
                    "service" => self.serv_addr.as_deref().is_some_and(|s| {
                        valid(s) && super::config::endpoint(s.trim(), &json!({"scheme":"forbidden","port":"required"}))
                    }),
                    "terminal" => self.terminal_path.as_deref().is_none_or(|s| {
                        let path = s.trim();
                        let unquoted = ['"', '\''].into_iter()
                            .find_map(|q| path.strip_prefix(q)?.strip_suffix(q))
                            .unwrap_or(path);
                        valid(s) && regex::Regex::new(r#"^(?:[A-Za-z]:[\\/]|\\\\[^\\/:<>\"|?*]+[\\/][^\\/:<>\"|?*]+)[^<>:\"|?*]*$"#)
                            .unwrap().is_match(unquoted)
                    }),
                    _ => false,
                };
                if !valid(&self.token) || !connection {
                    return Err(Error::invalid("掘金行情配置无效"));
                }
                "cn_stock".to_owned()
            }
            "custom" if !self.code.trim().is_empty() => return Ok(()),
            "custom" => return Err(Error::invalid("请提供自定义行情函数")),
            _ => return Err(Error::invalid("未知的模拟行情来源")),
        };
        if market.is_some_and(|m| m != expected) {
            return Err(Error::invalid("所选行情来源不支持该市场"));
        }
        Ok(())
    }
}

pub fn quote_source(data: Value) -> Result<Value> {
    let mut source: Source = serde_json::from_value(data)?;
    source.validate(None)?;
    Ok(json!(source))
}

pub(super) fn validate(config: &Value, market: Option<&str>) -> Result<Value> {
    let mut data: Settings = serde_json::from_value(config.clone())?;
    if data
        .broker_type
        .as_deref()
        .is_some_and(|s| s != "rebalance_signal")
    {
        return Err(Error::invalid("账户配置与交易接口不匹配"));
    }
    if data.account_code.as_deref().is_some_and(|s| !s.is_empty()) {
        return Err(Error::invalid("请将旧账户函数改为期初资产配置"));
    }
    if !(0.0..=10000.).contains(&data.follow_fee_bps) {
        return Err(Error::invalid("模拟手续费率必须在 0 到 10000 bp 之间"));
    }
    if data.follow_leverage == Some(0)
        || !matches!(
            data.follow_margin_mode.as_str(),
            "account" | "cross" | "isolated"
        )
    {
        return Err(Error::invalid("合约杠杆或保证金模式无效"));
    }
    if let Some(rules) = &data.contract_rules {
        if data.follow_margin_mode == "account" {
            return Err(Error::invalid("请指定模拟保证金模式"));
        }
        rules.validate(
            data.follow_leverage
                .ok_or_else(|| Error::invalid("请指定合约杠杆"))?,
        )?;
    }
    data.manual_assets.validate()?;
    data.quote_source.validate(market)?;
    let mut normalized = json!(data);
    normalized.as_object_mut().unwrap().remove("broker_type");
    Ok(normalized)
}
