//! 保护规则及其一次性决定。成交和发送进度由账户持有。
mod rules;
use super::{Error, Result};
use crate::runtime::timing::{day_close, When};
use axile_accounting::market::MarketSchedule;
pub use rules::{Rules, Subject};
use serde::{Deserialize, Serialize};

pub const EPS: f64 = 1e-9;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum Basis {
    #[default]
    Last,
    Bid,
    Ask,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    TakeProfit,
    StopLoss,
    Above,
    Below,
    ExitAt,
    CancelEntry,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rule {
    pub kind: Kind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub algorithm: Option<serde_json::Value>,
    pub ticks: Option<u32>,
    pub price: Option<f64>,
    pub quantity: Option<f64>,
    pub trading_minutes: Option<u32>,
    pub at_ms: Option<i64>,
    pub before_close_seconds: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    pub id: String,
    pub signal_ms: Option<i64>,
    pub expires_ms: Option<i64>,
    #[serde(default)]
    pub basis: Basis,
    pub rules: Vec<Rule>,
}

/// 条件单只产生一次退出意图；数量、方向和触发证据冻结在意图中，
/// 之后的委托拆分、账本核对和成交结算由执行层负责。
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ExitIntentKind {
    Reduce,
    CancelEntry,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ExitIntent {
    pub id: String,
    pub group_id: String,
    pub symbol: String,
    pub long: bool,
    pub tick: f64,
    pub quantity: Option<f64>,
    pub parent: Option<String>,
    pub kind: ExitIntentKind,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub rule_id: String,
    pub algorithm: serde_json::Value,
    pub triggered_ms: i64,
    pub evidence: Option<f64>,
    pub quote_ms: Option<i64>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Waiting,
    Monitoring,
    #[serde(alias = "executing", alias = "partial")]
    Triggered,
    Blocked,
    Completed,
    Cancelled,
    Expired,
    Invalidated,
}
impl State {
    pub fn active(self) -> bool {
        !matches!(
            self,
            Self::Completed | Self::Cancelled | Self::Expired | Self::Invalidated
        )
    }
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Order {
    pub id: String,
    pub kind: Kind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub algorithm: Option<serde_json::Value>,
    pub state: State,
    pub level: Option<f64>,
    pub ticks: Option<u32>,
    pub due_ms: Option<i64>,
    pub quantity: Option<f64>,
    pub triggered_ms: Option<i64>,
    pub evidence: Option<f64>,
    pub quote_ms: Option<i64>,
}

pub(super) fn valid(n: f64) -> bool {
    n.is_finite() && n > 0.
}
pub fn aligned(n: f64, tick: f64) -> bool {
    valid(n) && valid(tick) && (n / tick - (n / tick).round()).abs() < 1e-7
}

// 只累计合约实际交易时间，保留信号的秒和毫秒。夜盘的收盘上限取所属交易日日盘。
pub(super) fn deadline(
    rule: &Rule,
    market: MarketSchedule,
    symbol: &str,
    start: i64,
) -> Result<i64> {
    let invalid = || Error::invalid("无效的交易时间条件");
    if rule.at_ms.is_some() && rule.trading_minutes.is_some() {
        return Err(invalid());
    }
    let mut due = rule.at_ms.unwrap_or(i64::MAX);
    let from_us = start.checked_mul(1000).ok_or_else(invalid)?;
    if let Some(seconds) = rule.before_close_seconds {
        let close = day_close(market, symbol, from_us)? / 1000;
        due = due.min(close - i64::from(seconds) * 1000);
    }
    if let Some(minutes) = rule.trading_minutes {
        if !(1..=1440).contains(&minutes) || due <= start {
            return Err(invalid());
        }
        let cutoff = rule.before_close_seconds.map(|_| due * 1000);
        due = When::Minutes(minutes)
            .resolve(market, symbol, from_us, cutoff)?
            .due_us
            / 1000;
    }
    if due <= start || due == i64::MAX {
        return Err(invalid());
    }
    Ok(due)
}

impl Order {
    pub(super) fn config(&self) -> &serde_json::Value {
        static DEFAULT: std::sync::LazyLock<serde_json::Value> = std::sync::LazyLock::new(
            || serde_json::json!({"method":"SINGLE-MAKER","params":{"price_strategy":"ACTIVE","close_order_type":"LIMIT"}}),
        );
        self.algorithm.as_ref().unwrap_or(&DEFAULT)
    }
}
