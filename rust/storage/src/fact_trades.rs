//! Bounded typed trade scan; no historical result or input JSON reconstruction.

use rusqlite::{Connection, Statement};

use crate::fact_prices::positive;
use crate::fact_ticks::Prices;

#[derive(Debug, Clone)]
pub(crate) struct Trade {
    pub symbol: String,
    pub time: i64,
    pub day: String,
    pub estimated: bool,
    pub side: String,
    pub quantity: Option<f64>,
    pub price: Option<f64>,
    pub reference: Option<f64>,
    /// Contract multiplier including the fill's frozen FX rate, also consumed by WASM.
    pub multiplier: Option<f64>,
    pub reference_source: Option<&'static str>,
    pub value: Option<f64>,
    pub cost: Option<f64>,
    pub loss_bp: Option<f64>,
    pub fee: Option<f64>,
    pub fee_currency: Option<String>,
    pub fee_group: Option<axile_analysis_core::cost::GroupFee>,
}

fn timestamp(value: i64) -> Option<(i64, String)> {
    let time = crate::time_us::local_datetime(value).ok()?;
    Some((value, time.format("%Y-%m-%d").to_string()))
}

pub(crate) struct TradeReader<'a> {
    connection: &'a Connection,
    statement: Statement<'a>,
}

impl<'a> TradeReader<'a> {
    pub(crate) fn new(connection: &'a Connection) -> rusqlite::Result<Self> {
        Ok(Self { connection,statement: connection.prepare(
            "SELECT s.map_key,t.trade_time_us,t.trade_price,t.trade_volume,
                z.unit_multiplier * CASE
                    WHEN NOT t.conversion_recorded OR (v.state='malformed' AND v.malformed_value='null') THEN 1
                    WHEN v.rate>0 THEN v.rate END,
                COALESCE((SELECT lower(o.direction) FROM execution_order o
                    WHERE o.record_id=t.record_id AND o.path=s.path || '/orders'
                        AND o.order_id=t.order_id ORDER BY o.ordinal DESC LIMIT 1),'none'),
                CASE WHEN json_type(t.extra,'$.direction')='text' THEN json_extract(t.extra,'$.direction') END,
                CASE WHEN f.amount IS NOT NULL THEN -f.amount
                    WHEN json_type(t.extra,'$.commission') IN ('integer','real','text')
                    THEN json_extract(t.extra,'$.commission') END,coalesce(f.currency,t.fee_currency),
                CASE WHEN json_type(t.extra,'$.offset_flag') IS NOT NULL THEN t.collection_path || '/' || t.ordinal END,
                coalesce(a.trade_channel,e.channel_type,''),cast(json_extract(t.extra,'$.trading_day') as text)
             FROM execution_symbol_result s
             LEFT JOIN executerecord e ON e.id=s.record_id
             LEFT JOIN account a ON a.id=e.account_id
             JOIN business_trade_collection c ON c.record_id=s.record_id AND c.parent_path=s.path AND c.state='array'
             JOIN business_trade t ON t.record_id=c.record_id AND t.collection_path=c.path
             LEFT JOIN account_income_adjustment f ON f.record_id=t.record_id AND f.trade_path=t.path
             LEFT JOIN business_trade_conversion v ON v.record_id=t.record_id AND v.trade_path=t.path
             LEFT JOIN execution_symbol_sizing z ON z.record_id=s.record_id AND z.path=s.path || '/sizing'
             WHERE s.record_id=?1 ORDER BY s.ordinal,t.ordinal LIMIT ?2"
        )? })
    }

    pub(crate) fn read(
        &mut self,
        record: i64,
        created_at: i64,
        prices: &std::collections::BTreeMap<String, Prices>,
    ) -> Result<Vec<Trade>, String> {
        self.read_limit(record, created_at, prices, -1)
    }

    pub(crate) fn read_limit(
        &mut self,
        record: i64,
        created_at: i64,
        prices: &std::collections::BTreeMap<String, Prices>,
        limit: i64,
    ) -> Result<Vec<Trade>, String> {
        let fallback = timestamp(created_at).ok_or_else(|| {
            format!("SOURCE_FACTS_INCOMPLETE: record {record}: invalid execution time")
        })?;
        let rows = self
            .statement
            .query_map([record, limit], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<i64>>(1)?,
                    row.get::<_, Option<f64>>(2)?,
                    row.get::<_, Option<f64>>(3)?,
                    row.get::<_, Option<f64>>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, Option<String>>(6)?,
                    row.get::<_, rusqlite::types::Value>(7)?,
                    row.get::<_, Option<String>>(8)?,
                    row.get::<_, Option<String>>(9)?,
                    row.get::<_, String>(10)?,
                    row.get::<_, Option<String>>(11)?,
                ))
            })
            .map_err(|error| error.to_string())?;
        let connection = self.connection;
        let mut resolved = None;
        rows.map(|row| {
            let (
                symbol,
                raw_time,
                price,
                quantity,
                multiplier,
                order_side,
                extra_side,
                fee,
                mut currency,
                path,
                channel,
                raw_day,
            ) = row.map_err(|error| error.to_string())?;
            let side = if matches!(order_side.as_str(), "buy" | "sell") {
                order_side
            } else {
                extra_side
                    .map(|side| side.to_lowercase())
                    .filter(|side| matches!(side.as_str(), "buy" | "sell"))
                    .unwrap_or_else(|| "none".into())
            };
            let price = positive(price);
            let quantity = positive(quantity);
            let multiplier = positive(multiplier);
            let reference = prices.get(&symbol).and_then(|prices| prices.cost);
            let reference_source = prices.get(&symbol).and_then(|prices| prices.cost_source);
            let (value, cost, loss_bp) =
                axile_analysis_core::trade_value(price, quantity, multiplier, reference, &side);
            let parsed_time = raw_time.and_then(timestamp);
            let estimated = parsed_time.is_none();
            let (time, natural_day) = parsed_time.unwrap_or_else(|| fallback.clone());
            let day = crate::calendar::trading_day(connection, &channel, time, raw_day.as_deref())
                .map_err(|e| e.to_string())?
                .map_or(natural_day, |d| d.to_string());
            let mut fee = match fee {
                rusqlite::types::Value::Integer(value) => Some(value as f64),
                rusqlite::types::Value::Real(value) => Some(value),
                rusqlite::types::Value::Text(value) => value.parse().ok(),
                _ => None,
            }
            .filter(|value: &f64| value.is_finite());
            let mut fee_group = None;
            if let Some(path) = path.filter(|_| fee.is_none()) {
                if resolved.is_none() {
                    resolved = Some(
                        crate::ctp_fees::by_path(connection, record).map_err(|e| e.to_string())?,
                    );
                }
                if let Some(group) = resolved.as_ref().and_then(|map| map.get(&path)) {
                    if group.count == 1 {
                        fee = Some(group.amount);
                        currency = Some(group.currency.clone());
                    } else {
                        fee_group = Some(group.clone());
                    }
                }
            }
            Ok(Trade {
                fee_group,
                symbol,
                time,
                day,
                estimated,
                side,
                quantity,
                price,
                reference,
                reference_source,
                multiplier,
                value,
                cost,
                loss_bp,
                fee,
                fee_currency: currency.filter(|value| !value.trim().is_empty()),
            })
        })
        .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_trade_facts_preserve_unknown_zero_rebates_and_estimated_time() {
        use crate::business_facts_ops::{result_symbols, result_trades};
        let connection = crate::migrations::test_database();
        connection.execute_batch(
            "INSERT INTO executerecord(id, account_id, is_success, created_at_us) VALUES(1,1,1,0)"
        ).unwrap();
        let result = serde_json::json!({"symbol_results":{"A":{
            "sizing":{"unit_multiplier":2},
            "trades":[
                {"trade_price":101,"trade_volume":3,"value_conversion":{"rate":1.5},
                 "extra":{"commission":0,"direction":"buy"}},
                {"trade_time":"2026-01-01T09:00:00+08:00","extra":{"commission":-0.5}},
                {"extra":{"commission":true}}
            ]
        }}});
        result_symbols::write_result_symbols(&connection, 1, &result).unwrap();
        result_trades::insert_trades(&connection, 1, result.as_object().unwrap()).unwrap();
        let mut reader = TradeReader::new(&connection).unwrap();
        let trades = reader
            .read(1, 1767315600000000, &Default::default())
            .unwrap();
        assert_eq!(trades[0].value, Some(909.0));
        assert_eq!(trades[0].fee, Some(0.0));
        assert!(trades[0].estimated);
        assert_eq!(trades[1].fee, Some(-0.5));
        assert!(!trades[1].estimated);
        assert_eq!(trades[2].fee, None);
    }
}
