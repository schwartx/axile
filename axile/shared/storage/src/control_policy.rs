//! 账户控制配置的类型、校验与策略合并；存储保留调用方的稀疏 JSON。

use axile_accounting::control::{Policy, Rules};
use std::collections::{BTreeMap, BTreeSet};

use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::Value;

/// 持久化额度策略的指令词表。CTP 的逻辑撤单与实际柜台撤单分属不同额度。
pub const COMMON_OPERATIONS: &[&str] =
    &["place_order", "cancel_order", "query_order", "query_trades"];
pub const CTP_REQUESTS: &[&str] = &[
    "authenticate",
    "trader_login",
    "query_settlement_status",
    "confirm_settlement",
    "cancel_order_ctp",
    "query_instruments",
    "query_commission_rates",
    "query_margin_rates",
    "query_account",
    "query_positions",
    "query_depth_market_data",
    "query_orders",
    "ctp_query_trades",
    "query_settlement_info",
    "option_exercise",
    "option_abandon",
    "option_self_close",
    "cancel_option_exercise",
    "cancel_option_abandon",
    "cancel_option_self_close",
];
pub const CTP_GROUP: &str = "ctp_td_global";

pub fn operations() -> impl Iterator<Item = &'static str> {
    COMMON_OPERATIONS.iter().chain(CTP_REQUESTS).copied()
}

pub fn operation_label(op: &str) -> &str {
    match op {
        "place_order" => "下单",
        "cancel_order" => "撤单",
        "cancel_order_ctp" => "撤单",
        "query_order" => "查询订单",
        "query_orders" => "查询订单",
        "query_trades" => "查询成交",
        "ctp_query_trades" => "查询成交",
        "query_account" => "查询账户",
        "query_positions" => "查询持仓",
        "query_depth_market_data" => "查询行情快照",
        "query_commission_rates" => "查询手续费率",
        "query_margin_rates" => "查询保证金率",
        "query_instruments" => "查询合约",
        "authenticate" => "认证",
        "trader_login" => "交易登录",
        "query_settlement_status" => "查询结算状态",
        "confirm_settlement" => "确认结算",
        "query_settlement_info" => "查询结算信息",
        "option_exercise" => "期权行权",
        "option_abandon" => "放弃期权行权",
        "option_self_close" => "期权自对冲",
        "cancel_option_exercise" => "撤销期权行权",
        "cancel_option_abandon" => "撤销放弃期权行权",
        "cancel_option_self_close" => "撤销期权自对冲",
        _ => op,
    }
}

pub fn is_cleanup_operation(op: &str) -> bool {
    op.starts_with("query_") || matches!(op, "cancel_order" | "cancel_order_ctp")
}

#[derive(Debug, Serialize)]
pub struct ConfigError {
    pub code: &'static str,
    pub path: Vec<String>,
    pub message: String,
}

impl ConfigError {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            path: Vec::new(),
            message: message.into(),
        }
    }

    pub fn at(mut self, key: impl Into<String>) -> Self {
        self.path.insert(0, key.into());
        self
    }
}

impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ConfigError {}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[cfg_attr(feature = "python", pyo3::pyclass(eq, eq_int, frozen, from_py_object))]
pub enum AccountControlTriggerBehavior {
    #[default]
    WAIT,
    BLOCK,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(remote = "Self", deny_unknown_fields)]
#[cfg_attr(feature = "python", pyo3::pyclass(get_all, frozen, from_py_object))]
pub struct AccountControlRuleOverride {
    #[serde(default)]
    pub limit: Option<i64>,
    #[serde(default)]
    pub on_trigger: Option<AccountControlTriggerBehavior>,
    #[serde(default)]
    pub unlimited: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(remote = "Self", deny_unknown_fields)]
#[cfg_attr(feature = "python", pyo3::pyclass(get_all, frozen, from_py_object))]
pub struct AccountControlRule {
    pub limit: i64,
    pub on_trigger: AccountControlTriggerBehavior,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(remote = "Self", deny_unknown_fields)]
#[cfg_attr(feature = "python", pyo3::pyclass(get_all, frozen, from_py_object))]
pub struct AccountControlScopeOverride {
    #[serde(default)]
    pub per_minute: Option<AccountControlRuleOverride>,
    #[serde(default)]
    pub per_day: Option<AccountControlRuleOverride>,
    #[serde(default)]
    pub min_interval_ms: Option<AccountControlRuleOverride>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(remote = "Self", deny_unknown_fields)]
#[cfg_attr(feature = "python", pyo3::pyclass(get_all, frozen, from_py_object))]
pub struct AccountControlScopePolicy {
    #[serde(default)]
    pub per_minute: Option<AccountControlRule>,
    #[serde(default)]
    pub per_day: Option<AccountControlRule>,
    #[serde(default)]
    pub min_interval_ms: Option<AccountControlRule>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(remote = "Self", deny_unknown_fields)]
#[cfg_attr(feature = "python", pyo3::pyclass(get_all, frozen, from_py_object))]
pub struct AccountControlOperationOverride {
    #[serde(default)]
    pub priority: Option<i64>,
    #[serde(default)]
    pub daily_warning_percent: Option<i64>,
    #[serde(default)]
    pub account: Option<AccountControlScopeOverride>,
    #[serde(default)]
    pub symbol: Option<AccountControlScopeOverride>,
}

fn default_priority() -> i64 {
    100
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(remote = "Self", deny_unknown_fields)]
#[cfg_attr(feature = "python", pyo3::pyclass(get_all, frozen, from_py_object))]
pub struct AccountControlOperationPolicy {
    #[serde(default = "default_priority")]
    pub priority: i64,
    #[serde(default)]
    pub daily_warning_percent: Option<i64>,
    #[serde(default)]
    pub account: AccountControlScopePolicy,
    #[serde(default)]
    pub symbol: Option<AccountControlScopePolicy>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(remote = "Self", deny_unknown_fields)]
#[cfg_attr(feature = "python", pyo3::pyclass(get_all, frozen, from_py_object))]
pub struct AccountControlOverride {
    #[serde(default)]
    pub timezone: Option<String>,
    #[serde(default)]
    pub operations: BTreeMap<String, AccountControlOperationOverride>,
    #[serde(default)]
    pub groups: BTreeMap<String, AccountControlScopeOverride>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(remote = "Self", deny_unknown_fields)]
#[cfg_attr(feature = "python", pyo3::pyclass(get_all, frozen, from_py_object))]
pub struct AccountControlPolicy {
    pub timezone: String,
    #[serde(default)]
    pub operations: BTreeMap<String, AccountControlOperationPolicy>,
    #[serde(default)]
    pub groups: BTreeMap<String, AccountControlScopePolicy>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(remote = "Self", deny_unknown_fields)]
#[cfg_attr(feature = "python", pyo3::pyclass(get_all, frozen, from_py_object))]
pub struct EffectiveAccountControlPolicy {
    pub preset_key: String,
    pub timezone: String,
    #[serde(default)]
    pub operations: BTreeMap<String, AccountControlOperationPolicy>,
    #[serde(default)]
    pub groups: BTreeMap<String, AccountControlScopePolicy>,
    #[serde(default)]
    pub operation_groups: BTreeMap<String, BTreeSet<String>>,
}

// JSON 配置只接受对象，禁止 Serde 的结构体位置数组形式。
macro_rules! object_serde {
    ($($name:ident),+ $(,)?) => {$ (
        impl Serialize for $name {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                Self::serialize(self, serializer)
            }
        }
        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                struct ObjectVisitor;
                impl<'de> serde::de::Visitor<'de> for ObjectVisitor {
                    type Value = $name;
                    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                        f.write_str("a configuration object")
                    }
                    fn visit_map<A: serde::de::MapAccess<'de>>(self, map: A) -> Result<$name, A::Error> {
                        $name::deserialize(serde::de::value::MapAccessDeserializer::new(map))
                    }
                }
                deserializer.deserialize_map(ObjectVisitor)
            }
        }
    )+};
}

object_serde!(
    AccountControlRuleOverride,
    AccountControlRule,
    AccountControlScopeOverride,
    AccountControlScopePolicy,
    AccountControlOperationOverride,
    AccountControlOperationPolicy,
    AccountControlOverride,
    AccountControlPolicy,
    EffectiveAccountControlPolicy,
);

pub trait Validate {
    fn validate(&self) -> Result<(), ConfigError>;
}

pub fn parse<T: DeserializeOwned + Validate>(value: Value) -> Result<T, ConfigError> {
    let result: T = decode(value)?;
    result.validate()?;
    Ok(result)
}

pub fn decode<T: DeserializeOwned>(value: Value) -> Result<T, ConfigError> {
    serde_path_to_error::deserialize(value).map_err(|error| {
        let mut failure = ConfigError::new(
            "CONTROL_CONFIG_INVALID_STRUCTURE",
            error.inner().to_string(),
        );
        failure.path = error
            .path()
            .iter()
            .filter_map(|segment| match segment {
                serde_path_to_error::Segment::Map { key } => Some(key.clone()),
                serde_path_to_error::Segment::Seq { index } => Some(index.to_string()),
                serde_path_to_error::Segment::Enum { variant } => Some(variant.clone()),
                serde_path_to_error::Segment::Unknown => None,
            })
            .collect();
        failure
    })
}

fn timezone(value: &str) -> Result<(), ConfigError> {
    value.parse::<chrono_tz::Tz>().map(|_| ()).map_err(|_| {
        ConfigError::new(
            "CONTROL_CONFIG_INVALID_TIMEZONE",
            format!("无效的 timezone: {value}"),
        )
        .at("timezone")
    })
}

fn limit(value: i64) -> Result<(), ConfigError> {
    if value < 0 {
        return Err(ConfigError::new(
            "CONTROL_CONFIG_OUT_OF_RANGE",
            "limit must be greater than or equal to 0",
        )
        .at("limit"));
    }
    Ok(())
}

fn warning(value: Option<i64>) -> Result<(), ConfigError> {
    if value.is_some_and(|value| !(1..=99).contains(&value)) {
        return Err(ConfigError::new(
            "CONTROL_CONFIG_OUT_OF_RANGE",
            "daily_warning_percent 必须在 1..99 之间",
        )
        .at("daily_warning_percent"));
    }
    Ok(())
}

impl Validate for AccountControlRuleOverride {
    fn validate(&self) -> Result<(), ConfigError> {
        if let Some(value) = self.limit {
            limit(value)?;
        }
        if self.unlimited && (self.limit.is_some() || self.on_trigger.is_some()) {
            return Err(ConfigError::new(
                "CONTROL_CONFIG_CONFLICT",
                "unlimited 与 limit/on_trigger 互斥，不能同时设置",
            )
            .at("unlimited"));
        }
        Ok(())
    }
}

impl Validate for AccountControlRule {
    fn validate(&self) -> Result<(), ConfigError> {
        limit(self.limit)
    }
}

impl Validate for AccountControlScopeOverride {
    fn validate(&self) -> Result<(), ConfigError> {
        for (key, rule) in [
            ("per_minute", &self.per_minute),
            ("per_day", &self.per_day),
            ("min_interval_ms", &self.min_interval_ms),
        ] {
            if let Some(rule) = rule {
                rule.validate().map_err(|error| error.at(key))?;
            }
        }
        if let Some(rule) = &self.min_interval_ms {
            if rule.unlimited {
                return Err(ConfigError::new(
                    "CONTROL_CONFIG_PROTECTED_RULE",
                    "min_interval_ms 不允许设置为不限制（交易接口硬保护不可解除）",
                )
                .at("unlimited")
                .at("min_interval_ms"));
            }
            if rule.limit.is_some_and(|value| value <= 0) {
                return Err(ConfigError::new(
                    "CONTROL_CONFIG_OUT_OF_RANGE",
                    "min_interval_ms.limit 必须大于 0",
                )
                .at("limit")
                .at("min_interval_ms"));
            }
        }
        Ok(())
    }
}

impl Validate for AccountControlScopePolicy {
    fn validate(&self) -> Result<(), ConfigError> {
        for (key, rule) in [
            ("per_minute", &self.per_minute),
            ("per_day", &self.per_day),
            ("min_interval_ms", &self.min_interval_ms),
        ] {
            if let Some(rule) = rule {
                rule.validate().map_err(|error| error.at(key))?;
            }
        }
        if self
            .min_interval_ms
            .as_ref()
            .is_some_and(|rule| rule.limit <= 0)
        {
            return Err(ConfigError::new(
                "CONTROL_CONFIG_OUT_OF_RANGE",
                "min_interval_ms.limit 必须大于 0",
            )
            .at("limit")
            .at("min_interval_ms"));
        }
        Ok(())
    }
}

impl Validate for AccountControlOperationOverride {
    fn validate(&self) -> Result<(), ConfigError> {
        warning(self.daily_warning_percent)?;
        for (key, scope) in [("account", &self.account), ("symbol", &self.symbol)] {
            if let Some(scope) = scope {
                scope.validate().map_err(|error| error.at(key))?;
            }
        }
        Ok(())
    }
}

impl Validate for AccountControlOperationPolicy {
    fn validate(&self) -> Result<(), ConfigError> {
        warning(self.daily_warning_percent)?;
        self.account
            .validate()
            .map_err(|error| error.at("account"))?;
        if let Some(scope) = &self.symbol {
            scope.validate().map_err(|error| error.at("symbol"))?;
        }
        Ok(())
    }
}

fn operation_key(key: &str, warning: Option<i64>) -> Result<(), ConfigError> {
    if !operations().any(|name| name == key) {
        return Err(ConfigError::new(
            "CONTROL_CONFIG_UNKNOWN_OPERATION",
            format!("未注册的 operation key: {key}"),
        ));
    }
    if warning.is_some() && !matches!(key, "place_order" | "cancel_order") {
        return Err(ConfigError::new(
            "CONTROL_CONFIG_UNSUPPORTED_WARNING",
            "每日额度预警仅支持账户报单和撤单",
        )
        .at("daily_warning_percent"));
    }
    Ok(())
}

fn group_key(key: &str) -> Result<(), ConfigError> {
    if key != CTP_GROUP {
        return Err(ConfigError::new(
            "CONTROL_CONFIG_UNKNOWN_GROUP",
            format!("未注册的 group key: {key}"),
        ));
    }
    Ok(())
}

impl Validate for AccountControlOverride {
    fn validate(&self) -> Result<(), ConfigError> {
        if let Some(value) = &self.timezone {
            timezone(value)?;
        }
        for (key, operation) in &self.operations {
            operation_key(key, operation.daily_warning_percent)
                .and_then(|_| operation.validate())
                .map_err(|error| error.at(key).at("operations"))?;
        }
        for (key, scope) in &self.groups {
            group_key(key)
                .and_then(|_| scope.validate())
                .map_err(|error| error.at(key).at("groups"))?;
        }
        Ok(())
    }
}

fn validate_policy(
    timezone_name: &str,
    operations: &BTreeMap<String, AccountControlOperationPolicy>,
    groups: &BTreeMap<String, AccountControlScopePolicy>,
) -> Result<(), ConfigError> {
    timezone(timezone_name)?;
    for (key, operation) in operations {
        operation_key(key, operation.daily_warning_percent)
            .and_then(|_| operation.validate())
            .map_err(|error| error.at(key).at("operations"))?;
    }
    for (key, scope) in groups {
        group_key(key)
            .and_then(|_| scope.validate())
            .map_err(|error| error.at(key).at("groups"))?;
    }
    Ok(())
}

impl Validate for AccountControlPolicy {
    fn validate(&self) -> Result<(), ConfigError> {
        validate_policy(&self.timezone, &self.operations, &self.groups)
    }
}

impl Validate for EffectiveAccountControlPolicy {
    fn validate(&self) -> Result<(), ConfigError> {
        validate_policy(&self.timezone, &self.operations, &self.groups)?;
        validate_operation_groups(&self.operation_groups)
    }
}

fn validate_operation_groups(
    groups: &BTreeMap<String, BTreeSet<String>>,
) -> Result<(), ConfigError> {
    for (operation, groups) in groups {
        operation_key(operation, None)
            .map_err(|error| error.at(operation).at("operation_groups"))?;
        for group in groups {
            group_key(group).map_err(|error| error.at(operation).at("operation_groups"))?;
        }
    }
    Ok(())
}

pub fn parse_override(value: Value) -> Result<Option<AccountControlOverride>, ConfigError> {
    if value.is_null() {
        return Ok(None);
    }
    parse(value).map(Some)
}

pub fn public_override(value: &Value) -> Result<Value, ConfigError> {
    Ok(serde_json::to_value(parse_override(value.clone())?)
        .expect("control policy serializes to JSON"))
}

fn resolve_rule(
    preset: Option<&AccountControlRuleOverride>,
    override_: Option<&AccountControlRuleOverride>,
) -> Option<AccountControlRule> {
    let mut limit = None;
    let mut on_trigger = AccountControlTriggerBehavior::WAIT;
    for rule in [preset, override_].into_iter().flatten() {
        if rule.unlimited {
            limit = None;
            on_trigger = AccountControlTriggerBehavior::WAIT;
            continue;
        }
        if rule.limit.is_some() {
            limit = rule.limit;
        }
        if limit.is_some() && rule.on_trigger.is_some() {
            on_trigger = rule.on_trigger.unwrap();
        }
    }
    limit.map(|limit| AccountControlRule { limit, on_trigger })
}

fn resolve_scope(
    preset: Option<&AccountControlScopeOverride>,
    override_: Option<&AccountControlScopeOverride>,
) -> AccountControlScopePolicy {
    AccountControlScopePolicy {
        per_minute: resolve_rule(
            preset.and_then(|s| s.per_minute.as_ref()),
            override_.and_then(|s| s.per_minute.as_ref()),
        ),
        per_day: resolve_rule(
            preset.and_then(|s| s.per_day.as_ref()),
            override_.and_then(|s| s.per_day.as_ref()),
        ),
        min_interval_ms: resolve_rule(
            preset.and_then(|s| s.min_interval_ms.as_ref()),
            override_.and_then(|s| s.min_interval_ms.as_ref()),
        ),
    }
}

fn resolve_operation(
    preset: Option<&AccountControlOperationOverride>,
    override_: Option<&AccountControlOperationOverride>,
) -> AccountControlOperationPolicy {
    let preset_symbol = preset.and_then(|op| op.symbol.as_ref());
    let override_symbol = override_.and_then(|op| op.symbol.as_ref());
    AccountControlOperationPolicy {
        priority: override_
            .and_then(|op| op.priority)
            .or_else(|| preset.and_then(|op| op.priority))
            .unwrap_or_else(default_priority),
        // 操作覆盖存在时，缺省预警表示关闭，不继承预设。
        daily_warning_percent: override_.or(preset).and_then(|op| op.daily_warning_percent),
        account: resolve_scope(
            preset.and_then(|op| op.account.as_ref()),
            override_.and_then(|op| op.account.as_ref()),
        ),
        symbol: if preset_symbol.is_none() && override_symbol.is_none() {
            None
        } else {
            Some(resolve_scope(preset_symbol, override_symbol))
        },
    }
}

fn limits(minute: i64, day: Option<i64>, interval: Option<i64>) -> AccountControlScopeOverride {
    let rule = |limit, behavior| AccountControlRuleOverride {
        limit: Some(limit),
        on_trigger: Some(behavior),
        unlimited: false,
    };
    use AccountControlTriggerBehavior::{BLOCK, WAIT};
    AccountControlScopeOverride {
        per_minute: Some(rule(minute, WAIT)),
        per_day: day.map(|limit| rule(limit, BLOCK)),
        min_interval_ms: interval.map(|limit| rule(limit, WAIT)),
    }
}

fn order(
    priority: i64,
    minute: i64,
    day: i64,
    interval: i64,
    symbol_interval: i64,
) -> AccountControlOperationOverride {
    AccountControlOperationOverride {
        priority: Some(priority),
        account: Some(limits(minute, Some(day), Some(interval))),
        symbol: Some(limits(10, None, Some(symbol_interval))),
        ..Default::default()
    }
}

fn preset(key: &str) -> Result<&'static AccountControlOverride, ConfigError> {
    use std::sync::LazyLock;
    static DEFAULT: LazyLock<AccountControlOverride> = LazyLock::new(|| AccountControlOverride {
        operations: BTreeMap::from([
            ("place_order".into(), order(100, 20, 5000, 300, 300)),
            ("cancel_order".into(), order(100, 30, 800, 200, 200)),
            ("query_order".into(), order(100, 120, 5000, 100, 300)),
        ]),
        ..Default::default()
    });
    static CTP: LazyLock<AccountControlOverride> = LazyLock::new(|| {
        let priority = |value| AccountControlOperationOverride {
            priority: Some(value),
            ..Default::default()
        };
        let query = |value, minute, day| AccountControlOperationOverride {
            account: Some(limits(minute, Some(day), None)),
            ..priority(value)
        };
        let option = |day, minute| AccountControlOperationOverride {
            account: Some(limits(10, Some(day), Some(1000))),
            symbol: Some(limits(minute, None, Some(500))),
            ..priority(10)
        };
        AccountControlOverride {
            operations: BTreeMap::from([
                ("authenticate".into(), priority(20)),
                ("trader_login".into(), priority(20)),
                ("query_settlement_status".into(), query(20, 20, 200)),
                ("confirm_settlement".into(), priority(20)),
                ("place_order".into(), order(10, 30, 5000, 500, 300)),
                ("cancel_order".into(), order(0, 60, 400, 200, 200)),
                ("query_order".into(), order(100, 60, 2000, 1500, 300)),
                ("query_margin_rates".into(), query(100, 30, 2000)),
                ("query_commission_rates".into(), query(100, 30, 2000)),
                ("query_instruments".into(), query(100, 60, 2000)),
                ("query_account".into(), query(100, 60, 2000)),
                ("query_positions".into(), query(100, 60, 2000)),
                ("query_depth_market_data".into(), query(100, 60, 20_000)),
                ("query_orders".into(), query(100, 60, 2000)),
                ("ctp_query_trades".into(), query(100, 60, 2000)),
                ("query_settlement_info".into(), query(100, 20, 200)),
                ("option_exercise".into(), option(200, 5)),
                ("option_abandon".into(), option(200, 5)),
                ("option_self_close".into(), option(100, 3)),
                ("cancel_order_ctp".into(), priority(0)),
                ("cancel_option_exercise".into(), priority(0)),
                ("cancel_option_abandon".into(), priority(0)),
                ("cancel_option_self_close".into(), priority(0)),
            ]),
            groups: BTreeMap::from([(
                CTP_GROUP.into(),
                AccountControlScopeOverride {
                    min_interval_ms: Some(AccountControlRuleOverride {
                        limit: Some(1500),
                        on_trigger: Some(AccountControlTriggerBehavior::WAIT),
                        unlimited: false,
                    }),
                    ..Default::default()
                },
            )]),
            ..Default::default()
        }
    });
    match key {
        "default" => Ok(&DEFAULT),
        "ctp" => Ok(&CTP),
        _ => Err(ConfigError::new(
            "CONTROL_CONFIG_UNKNOWN_PRESET",
            format!("未知的账户控制 preset: {key}"),
        )
        .at("account_control_preset")),
    }
}

pub fn ensure_compatible(key: &str, broker_type: &str) -> Result<(), ConfigError> {
    preset(key)?;
    if key == "ctp" && broker_type != "ctp" {
        return Err(ConfigError::new(
            "CONTROL_CONFIG_INCOMPATIBLE_PRESET",
            format!("账户控制 preset `{key}` 与 broker_type `{broker_type}` 不兼容"),
        )
        .at("account_control_preset"));
    }
    Ok(())
}

pub fn resolve(
    preset_key: String,
    override_: Option<&AccountControlOverride>,
) -> Result<EffectiveAccountControlPolicy, ConfigError> {
    let preset = preset(&preset_key)?;
    let mut operation_groups = BTreeMap::new();
    if preset_key == "ctp" {
        for op in CTP_REQUESTS.iter().copied().chain(["place_order"]) {
            operation_groups.insert(op.to_owned(), BTreeSet::from([CTP_GROUP.to_owned()]));
        }
    }
    let empty = AccountControlOverride::default();
    let override_ = override_.unwrap_or(&empty);
    Ok(EffectiveAccountControlPolicy {
        preset_key,
        timezone: override_
            .timezone
            .as_ref()
            .or(preset.timezone.as_ref())
            .map_or("Asia/Shanghai", String::as_str)
            .into(),
        operations: operations()
            .map(|key| {
                (
                    key.to_owned(),
                    resolve_operation(preset.operations.get(key), override_.operations.get(key)),
                )
            })
            .collect(),
        groups: [CTP_GROUP]
            .into_iter()
            .map(|key| {
                (
                    key.to_owned(),
                    resolve_scope(preset.groups.get(key), override_.groups.get(key)),
                )
            })
            .collect(),
        operation_groups,
    })
}

fn control_rules(scope: &AccountControlScopePolicy) -> Rules {
    [&scope.per_day, &scope.per_minute, &scope.min_interval_ms].map(|rule| {
        rule.as_ref().map(|r| {
            (
                r.limit,
                r.on_trigger == AccountControlTriggerBehavior::BLOCK,
            )
        })
    })
}
pub(crate) fn control_input(
    zone: &str,
    ops: &BTreeMap<String, AccountControlOperationPolicy>,
    groups: &BTreeMap<String, AccountControlScopePolicy>,
) -> Policy {
    (
        zone.into(),
        ops.iter()
            .map(|(key, v)| {
                (
                    key.clone(),
                    (
                        v.priority,
                        control_rules(&v.account),
                        v.symbol.as_ref().map(control_rules),
                        v.daily_warning_percent,
                        Vec::new(),
                    ),
                )
            })
            .collect(),
        groups
            .iter()
            .map(|(k, v)| (k.clone(), control_rules(v)))
            .collect(),
    )
}
impl EffectiveAccountControlPolicy {
    pub fn engine_policy(&self) -> Policy {
        let mut policy = control_input(&self.timezone, &self.operations, &self.groups);
        for op in self.operation_groups.keys() {
            policy
                .1
                .entry(op.clone())
                .or_insert_with(|| (100, [None; 3], None, None, Vec::new()))
                .4 = self.operation_groups[op].iter().cloned().collect();
        }
        policy
    }
}
