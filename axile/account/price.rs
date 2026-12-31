//! 盘口与来源时间属于同一次观测。交易接口更正时间、补齐字段时保留原快照。
pub mod validation;
use axile_storage::number_value;
use serde_json::{json, Value};
use std::sync::Arc;

pub type Levels = Vec<(f64, f64)>;

pub(super) fn valid_side(side: &Levels, descending: bool) -> bool {
    side.first().is_some_and(|(_, q)| *q > 0.)
        && side
            .iter()
            .all(|(p, q)| p.is_finite() && q.is_finite() && *p > 0. && *q >= 0.)
        && side.windows(2).all(|pair| {
            if descending {
                pair[0].0 > pair[1].0
            } else {
                pair[0].0 < pair[1].0
            }
        })
}

pub fn valid(bids: &Levels, asks: &Levels) -> bool {
    valid_side(bids, true) && valid_side(asks, false) && bids[0].0 <= asks[0].0
}

// 信号跟随使用的标记价与可选资金费。行情不保留任何 SDK 对象。
pub type MarkEvent = (i64, f64, Option<f64>);

#[derive(Clone, PartialEq, Default)]
pub struct PriceData {
    pub row: Arc<(String, f64, Levels, Levels, f64, f64)>,
    pub timestamp: i64,
    pub update_time: String,
    pub volume_known: bool,
    pub volume_is_cumulative: bool,
    pub source: String,
    pub time_basis: String,
    pub native_symbol: String,
    pub exchange_id: String,
    pub trading_day: String,
    pub received_at: f64,
    pub lower_limit_price: f64,
    pub upper_limit_price: f64,
    pub pre_settlement_price: Option<f64>,
    pub volume_multiple: Option<f64>,
    pub price_tick: Option<f64>,
    pub valuation_reference: bool,
    pub valuation_source: Option<String>,
    pub event_date: String,
    pub event_clock: String,
    pub event_millisec: i64,
    pub event_time_source: String,
    pub event_time_status: String,
    pub event_time_reason: String,
    pub raw_trading_day: String,
    pub normalized_date: String,
    pub price_basis: String,
    pub last_trade_price: Option<f64>,
    pub mark_price: Option<f64>,
    pub quote_to_base_rate: Option<f64>,
    pub follow_events: Option<Vec<MarkEvent>>,
    pub sim_time_us: Option<i64>,
    pub sim_seq: Option<i64>,
    pub valid_until_us: Option<i64>,
    pub field_quality: Option<std::collections::HashMap<String, String>>,
    pub error: Option<String>,
}

// Python 快照和内部 JSON 共用字段顺序，非有限价格保留原值。
macro_rules! price_snapshot {
    ($($name:ident $(: $kind:ident)?),*; $($methods:tt)*) => {
        impl PriceData {
            pub(crate) fn into_quote(self) -> crate::pb::ValuationQuote {
                use crate::pb;
                let (symbol, last, bids, asks, volume, turnover) = self.row.as_ref();
                let levels = |rows: &Levels| rows.iter().map(|&(price, volume)| pb::Level { price, volume }).collect();
                pb::ValuationQuote {
                    symbol: symbol.clone(), last_price: *last, volume: *volume, turnover: *turnover,
                    bids: levels(bids), asks: levels(asks),
                    $($name: price_snapshot!(@wire $name, self.$name),)*
                }
            }

            pub fn payload(&self) -> Value {
                let (symbol, last, bids, asks, volume, turnover) = self.row.as_ref();
                let levels = |side: &Levels| Value::Array(side.iter().map(|&(p, q)| {
                    Value::Array(vec![number_value(p), number_value(q)])
                }).collect());
                let mut value = json!({"symbol": symbol});
                value["last_price"] = number_value(*last);
                value["bids"] = levels(bids);
                value["asks"] = levels(asks);
                value["volume"] = number_value(*volume);
                value["turnover"] = number_value(*turnover);
                $(value[stringify!($name)] = price_snapshot!(@value self.$name $(, $kind)?);)*
                value
            }
        }
        impl crate::pb::ValuationQuote {
            pub fn into_price(self) -> PriceData {
                let levels = |rows: Vec<crate::pb::Level>| rows.into_iter().map(|v| (v.price, v.volume)).collect();
                PriceData {
                    row: Arc::new((self.symbol, self.last_price, levels(self.bids), levels(self.asks), self.volume, self.turnover)),
                    $($name: price_snapshot!(@read $name, self.$name),)*
                }
            }
        }
    };
    (@wire field_quality, $v:expr) => { $v.map(|fields| pb::FieldQuality { fields }) };
    (@read field_quality, $v:expr) => { $v.map(|q| q.fields) };
    (@wire follow_events, $v:expr) => {
        $v.map(|rows| pb::MarkEvents {
            rows: rows.into_iter().map(|(time, price, rate)| pb::MarkEvent { time, price, rate }).collect()
        })
    };
    (@read follow_events, $v:expr) => {
        $v.map(|events| events.rows.into_iter().map(|e| (e.time, e.price, e.rate)).collect())
    };
    (@wire $name:ident, $v:expr) => { $v };
    (@read $name:ident, $v:expr) => { $v };
    (@value $v:expr, number) => { number_value($v) };
    (@value $v:expr, optional) => { $v.map_or(Value::Null, number_value) };
    (@value $v:expr, events) => {
        $v.as_ref().map_or(Value::Null, |rows| Value::Array(rows.iter().map(|&(t, p, rate)| {
            Value::Array(vec![t.into(), number_value(p), rate.map_or(Value::Null, number_value)])
        }).collect()))
    };
    (@value $v:expr) => { json!($v) };
}

#[macro_export]
macro_rules! price_fields {
    ($emit:ident $($methods:tt)*) => {
        $emit! {
            follow_events: events, timestamp, update_time, volume_known, volume_is_cumulative,
            source, time_basis, native_symbol, exchange_id,
            trading_day, received_at: number, lower_limit_price: number, upper_limit_price: number,
            pre_settlement_price: optional, volume_multiple: optional, price_tick: optional, valuation_reference,
            valuation_source, event_date, event_clock, event_millisec,
            event_time_source, event_time_status, event_time_reason, raw_trading_day,
            normalized_date, price_basis, last_trade_price: optional, mark_price: optional,
            quote_to_base_rate: optional, sim_time_us, sim_seq,
            valid_until_us, field_quality, error;
            $($methods)*
        }
    };
}

price_fields! { price_snapshot }

impl PriceData {
    pub fn known_volume(&self) -> Option<f64> {
        self.volume_known.then_some(self.row.4)
    }
    pub fn stock_reference_price(&self) -> f64 {
        let minute = (self.timestamp.div_euclid(60_000) + 8 * 60).rem_euclid(1440) as u16;
        axile_accounting::china_stock::reference_price(
            minute,
            self.row.1,
            self.row.2.first().map(|x| x.0),
            self.row.3.first().map(|x| x.0),
        )
    }
    pub fn reference_price(&self) -> f64 {
        if self.timestamp > 0 && self.row.1.is_finite() && self.row.1 > 0. {
            self.row.1
        } else {
            0.
        }
    }
    pub fn book_valid(&self) -> bool {
        valid(&self.row.2, &self.row.3)
    }
}
