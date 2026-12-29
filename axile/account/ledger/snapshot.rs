//! Rust 查询和 Python 视图共用字段映射。序列化在释放账本锁之后进行。
use super::Ledger;
use crate::runtime::{pb, Error, Result};
use axile_accounting::{
    activity::OrderRow,
    assets::{BasisRow, Conversion, Detail, FeeRow, Header, Index},
    conclusion,
    resident::{AssetView, LedgerResult, PositionRow, Resident},
};
use axile_storage::number_value;
use serde_json::{json, Map, Value};

// 与交易模型的 Python 导出保持相同的非有限数值表示。
macro_rules! field {
    (f64, $value:expr) => {
        number_value($value)
    };
    (Option<f64>, $value:expr) => {
        $value.map_or(Value::Null, number_value)
    };
    (Option<(Option<f64>, Option<f64>)>, $value:expr) => {
        $value.map_or(Value::Null, |(a, b)| {
            Value::Array(vec![
                a.map_or(Value::Null, number_value),
                b.map_or(Value::Null, number_value),
            ])
        })
    };
    ($other:ty, $value:expr) => {
        json!($value)
    };
}

macro_rules! native {
    ($name:ident { $($key:ident: $ty:ident $(<$param:tt>)? = ($i:tt $(,$j:tt)*),)* } : $row:ty) => {
        pub fn $name(row: &$row) -> Value {
            let mut fields = Map::new();
            $(fields.insert(stringify!($key).into(),field!($ty $(<$param>)?,row.$i $(.$j)*));)*
            Value::Object(fields)
        }
    };
}

#[macro_export]
macro_rules! fee_fields {
    ($emit:ident $name:ident $($rest:tt)*) => {
        $emit! { $name {
            symbol: str = (0,0),
            direction: str = (0,1),
            volume_multiple: Option<f64> = (0,2),
            trading_day: Option<String> = (1,0),
            exchange_id: Option<String> = (1,1),
            hedge_flag: Option<String> = (1,2),
            volume: Option<f64> = (2,0),
            position_cost: Option<f64> = (2,1),
            position_profit: Option<f64> = (2,2),
            commission: Option<f64> = (2,3),
            open_volume: Option<f64> = (3,0),
            open_amount: Option<f64> = (3,1),
            close_volume: Option<f64> = (3,2),
            close_amount: Option<f64> = (3,3),
        } $($rest)* }
    };
}
fee_fields! { native fee_fields: FeeRow }

#[macro_export]
macro_rules! position_fields {
    ($emit:ident $name:ident $($rest:tt)*) => {
        $emit! { $name {
            symbol: str = (0),
            volume: f64 = (2),
            available_volume: f64 = (3),
            market_value: Option<f64> = (4),
            avg_price: Option<f64> = (5),
            last_price: Option<f64> = (6),
            quote_asset: Option<String> = (7),
            today_volume: Option<f64> = (8,0,0),
            position_cost: Option<f64> = (8,0,1),
            previous_settlement_price: Option<f64> = (8,0,2),
            position_profit: Option<f64> = (8,0,3),
            volume_multiple: Option<f64> = (8,0,4),
            trading_day: str = (8,1),
            exchange_id: str = (8,2),
            native_symbol: str = (8,3),
            frozen: Option<f64> = (8,4),
            combination_origin: Option<String> = (8,6,0),
            valuation_reason: Option<String> = (8,6,1),
            valuation_source: Option<String> = (8,6,2),
            valuation_reference: bool = (8,6,3),
            quote_trading_day: Option<String> = (8,6,4),
            quote_timestamp: Option<i64> = (8,6,5),
            quote_update_time: Option<String> = (8,6,6),
        } $($rest)* }
    };
}
position_fields! { native position_fields: Detail }

#[macro_export]
macro_rules! assets_fields {
    ($emit:ident $name:ident $($rest:tt)*) => {
        $emit! { $name {
            total_asset: f64 = (0),
            market_value: Option<f64> = (2),
            currency: str = (3),
            update_time: str = (4,0),
            source: str = (5),
            broker_type: str = (6,0),
            trading_day: str = (6,1),
            commission: Option<f64> = (6,2),
            commission_currency: Option<String> = (6,3),
            cash_balance: Option<(Option<f64>, Option<f64>)> = (6,5),
            index_generation: Option<u64> = (6,7),
            positions_known: bool = (6,8),
        } $($rest)* }
    };
}
assets_fields! { native assets_fields: Header }

#[macro_export]
macro_rules! order_fields {
    ($emit:ident $name:ident $($rest:tt)*) => {
        $emit! { $name {
            symbol: str = (0,0),
            account_id: Option<String> = (2,account_id),
            order_id: str = (0,1),
            volume: f64 = (1,2),
            price: f64 = (1,3),
            status: str = (1,4),
            filled_volume: f64 = (1,5),
            avg_price: f64 = (1,6),
            create_time: str = (1,7),
            update_time: str = (1,8),
            native_symbol: str = (2,native_symbol),
            exchange_order_id: str = (2,exchange_order_id),
            trading_day: str = (2,trading_day),
            exchange_id: str = (2,exchange_id),
            offset: str = (2,offset),
            native_identity: Option<NativeIdentity> = (2,native_identity),
            avg_from_trades: bool = (2,avg_from_trades),
            exchange_time: Option<String> = (2,exchange_time),
            client_order_id: str = (2,client_order_id),
            position_side: str = (2,position_side),
            last_msg: str = (2,last_msg),
        } $($rest)* }
    };
}
order_fields! { native order_fields: OrderRow }

#[macro_export]
macro_rules! trade_fields {
    ($emit:ident $name:ident $($rest:tt)*) => {
        $emit! { $name {
            symbol: str = (0,0),
            account_id: Option<String> = (2,account_id),
            trading_day: str = (0,1),
            exchange_id: str = (0,2),
            trade_id: str = (0,3),
            weak_identity: bool = (2,weak_identity),
            order_id: str = (1,0),
            trade_time: str = (1,1),
            trade_volume: f64 = (1,2),
            trade_price: f64 = (1,3),
            trade_value: f64 = (1,4),
            native_symbol: str = (2,native_symbol),
            exchange_order_id: str = (2,exchange_order_id),
            direction: str = (2,direction),
            offset: str = (2,offset),
            position_side: str = (2,position_side),
            timestamp: Option<i64> = (2,timestamp),
            client_order_id: str = (2,client_order_id),
            realized_pnl: Option<f64> = (2,realized_pnl),
            commission: Option<f64> = (2,commission),
            commission_asset: str = (2,commission_asset),
            is_maker: Option<bool> = (2,is_maker),
            hedge_flag: str = (2,hedge_flag),
            order_sys_id: str = (2,order_sys_id),
            offset_flag: str = (2,offset_flag),
        } $($rest)* }
    };
}
trade_fields! { native trade_fields: axile_accounting::activity::TradeRow }

pub fn trade(row: &axile_accounting::activity::TradeRow) -> Value {
    let mut value = trade_fields(row);
    value["value_conversion"] = row.2.conversion.as_ref().map_or(Value::Null, conversion);
    value
}

pub const INDEX_FIELDS: [&str; 8] = [
    "symbol",
    "index",
    "ask_rate",
    "time_ms",
    "received_at",
    "source",
    "valuation_type",
    "assumed_at",
];

pub fn live_position(
    (symbol, long, qty, today, cost, frozen, _, free, avg, unit): PositionRow<'_>,
) -> Detail {
    let snapshot = (today, cost, None, None, unit);
    let facts = (
        snapshot,
        String::new(),
        String::new(),
        String::new(),
        Some(frozen),
        Vec::new(),
        Default::default(),
    );
    (symbol.into(), long, qty, free, None, avg, None, None, facts)
}

pub fn own_assets((header, mut details, live): AssetView<'_>) -> BasisRow {
    details.extend(live.into_iter().map(live_position));
    (header, details)
}

pub fn unavailable(time: String) -> Header {
    (
        0.,
        0.,
        None,
        "CNY".into(),
        (time, 0.),
        "unavailable".into(),
        Default::default(),
    )
}

fn index(row: &Index) -> Value {
    let values = [
        json!(row.0),
        number_value(row.1),
        row.2.map_or(Value::Null, number_value),
        row.3.map_or(Value::Null, number_value),
        row.4.map_or(Value::Null, number_value),
        json!(row.5),
        json!(row.6),
        row.7.map_or(Value::Null, number_value),
    ];
    Value::Object(
        INDEX_FIELDS
            .into_iter()
            .map(String::from)
            .zip(values)
            .collect(),
    )
}

pub(in crate::runtime) fn conversion(row: &Conversion) -> Value {
    let reference = match &row.3 {
        Some((quote, base, generation)) => json!({
            "quote_index": index(quote), "base_index": index(base), "generation":generation
        }),
        None => json!({}),
    };
    json!({"price_currency":row.0,"value_currency":row.1,"rate":number_value(row.2),"reference":reference})
}

/// 旧配置可能只保存了期初持仓的必填字段，回显时沿用账本的快照字段和默认值。
pub fn position_defaults() -> (Value, Value) {
    (
        position(&Detail::default(), false, None),
        fee_fields(&FeeRow::default()),
    )
}

pub fn position(row: &Detail, net: bool, isolated: Option<f64>) -> Value {
    let mut value = position_fields(row);
    value["direction"] = json!(if net {
        "净"
    } else if row.1 {
        "多头"
    } else {
        "空头"
    });
    value["isolated"] = isolated.map_or(Value::Null, number_value);
    value["fee_rows"] = Value::Array(row.8 .5.iter().map(fee_fields).collect());
    value
}

pub(in crate::runtime) fn basis_json((header, rows): &BasisRow) -> Value {
    assets(header, rows.iter().map(|p| position(p, false, None)))
}

pub fn assets(header: &Header, positions: impl Iterator<Item = Value>) -> Value {
    let mut value = assets_fields(header);
    let funds = &header.6;
    if let Some((amount, currency)) = &funds.9 {
        value["available_cash"] = Value::Null;
        value["unconverted_cash"] = json!({"amount":amount,"currency":currency});
    } else {
        value["available_cash"] = number_value(header.1);
    }
    value["positions"] = Value::Array(positions.collect());
    value["closed_position_fees"] = Value::Array(funds.4.iter().map(fee_fields).collect());
    value["asset_indices"] =
        Value::Object(funds.6.iter().map(|(k, v)| (k.clone(), index(v))).collect());
    value["contract_state"] = Value::Null;
    value
}

pub fn remaining_volume(row: &OrderRow) -> f64 {
    (row.1 .2 - row.1 .5).max(0.)
}

pub fn filled_ratio(row: &OrderRow) -> f64 {
    if row.1 .2 > 0. {
        row.1 .5 / row.1 .2
    } else {
        0.
    }
}

pub fn order(row: &OrderRow, execution: Option<String>) -> Value {
    let mut value = order_fields(row);
    let fields = &row.1;
    value["direction"] = json!(fields.0);
    value["order_type"] = json!(fields.1);
    value["execution_id"] = json!(execution);
    value["value_conversion"] = row.2.conversion.as_ref().map_or(Value::Null, conversion);
    value["remaining_volume"] = number_value(remaining_volume(row));
    value["filled_ratio"] = number_value(filled_ratio(row));
    value
}

fn symbol_results(
    rows: impl Iterator<Item = (OrderRow, Option<String>)>,
    entry: impl Fn(&str) -> Value,
) -> Value {
    let mut symbols = Map::new();
    for (row, execution) in rows {
        let symbol = &row.0 .0;
        let fields = symbols
            .entry(symbol.clone())
            .or_insert_with(|| entry(symbol));
        fields["orders"]
            .as_array_mut()
            .unwrap()
            .push(order(&row, execution));
    }
    Value::Object(symbols)
}

// 与 Python 导出共用账本列号。直接移交字符串和数值，不构造动态字段表。
macro_rules! wire_field {
    (cash_balance, $v:expr) => {
        $v.map(|(first, second)| pb::CashBalance { first, second })
    };
    ($key:ident, $v:expr) => {
        $v.into()
    };
}
macro_rules! wire {
    ($row:ident { $($key:ident: $ty:ident $(<$param:tt>)? = ($i:tt $(,$j:tt)*),)* } => $msg:ident { $($extra:ident),* }) => {
        pb::$msg { $($extra,)* $($key:wire_field!($key, $row.$i $(.$j)*),)* ..Default::default() }
    };
}
fn wire_fee(row: FeeRow) -> pb::PositionFee {
    fee_fields! { wire row => PositionFee {} }
}

impl Ledger {
    pub fn assets(&self, symbol: Option<&str>, execution: Option<&str>) -> LedgerResult<BasisRow> {
        self.lock().read_assets(symbol, execution).map(own_assets)
    }

    pub fn assets_snapshot(&self) -> Result<pb::AccountAssets> {
        let (header, rows) = self.assets(None, None)?;
        Self::wire_assets(header, rows)
    }

    pub(crate) fn wire_assets(header: Header, rows: Vec<Detail>) -> Result<pb::AccountAssets> {
        let positions = rows
            .into_iter()
            .map(|row| {
                let direction = if row.1 { "多头" } else { "空头" }.into();
                let fee_rows = row.8 .5.into_iter().map(wire_fee).collect();
                position_fields! { wire row => Position {direction,fee_rows} }
            })
            .collect();
        let closed_position_fees = header.6 .4.into_iter().map(wire_fee).collect();
        let asset_indices = header
            .6
             .6
            .into_iter()
            .map(|(key, row)| {
                (
                    key,
                    pb::AssetIndex {
                        symbol: row.0,
                        index: row.1,
                        ask_rate: row.2,
                        time_ms: row.3,
                        received_at: row.4,
                        source: row.5,
                        valuation_type: row.6,
                        assumed_at: row.7,
                    },
                )
            })
            .collect();
        let available_cash = header.1;
        let unconverted_cash = header
            .6
             .9
            .map(|(amount, currency)| pb::UnconvertedCash { amount, currency });
        Ok(
            assets_fields! { wire header => AccountAssets {available_cash,unconverted_cash,positions,closed_position_fees,asset_indices} },
        )
    }

    pub fn order_results(&self, key: &str) -> Option<Value> {
        let rows = self.execution_orders(key);
        (!rows.is_empty()).then(|| {
            symbol_results(
                rows.into_iter().map(|row| (row, None)),
                |symbol| json!({"symbol":symbol,"orders":[]}),
            )
        })
    }

    pub fn closed_result(&self, now_us: i64) -> Result<Value> {
        let (code, issue, rows) = self.read(Resident::closed_session);
        let time = axile_storage::utc_observation(now_us).map_err(Error::invalid)?;
        let symbols = symbol_results(rows.into_iter(), |symbol| {
            json!({
                "symbol":symbol,"status":"BLOCKED","outcome":"blocked","reason_code":conclusion::CLOSED,
                "error":issue,"outcome_reason":issue,"orders":[]
            })
        });
        let mut result = json!({
            "status": if issue.is_some() {"BLOCKED"} else {"NOOP"},
            "reason_code":code,"error":issue,"outcome_reason":issue.unwrap_or(conclusion::CLOSED_MESSAGE),
            "memory":{"message":conclusion::CLOSED_MESSAGE}
        });
        result["account_assets"] = assets(&unavailable(time), std::iter::empty());
        result["symbol_results"] = symbols;
        Ok(result)
    }
}
