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
            "SELECT s.map_key,t.trade_time_us,t.trade_price,t.trade_volume,z.unit_multiplier,
                COALESCE((SELECT lower(o.direction) FROM execution_order o
                    WHERE o.record_id=t.record_id AND o.path=s.path || '/orders'
                        AND o.order_id=t.order_id ORDER BY o.ordinal DESC LIMIT 1),'none'),
                CASE WHEN json_type(t.extra,'$.direction')='text' THEN json_extract(t.extra,'$.direction') END,
                CASE WHEN json_type(t.extra,'$.commission') IN ('integer','real','text')
                    THEN json_extract(t.extra,'$.commission') END,t.fee_currency,
                CASE WHEN json_type(t.extra,'$.offset_flag') IS NOT NULL THEN t.collection_path || '/' || t.ordinal END
             FROM execution_symbol_result s
             JOIN business_trade_collection c ON c.record_id=s.record_id AND c.parent_path=s.path AND c.state='array'
             JOIN business_trade t ON t.record_id=c.record_id AND t.collection_path=c.path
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
            let (time, day) = parsed_time.unwrap_or_else(|| fallback.clone());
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
    fn trade_timestamp_keeps_local_day_and_exact_microsecond_boundaries() {
        let time = crate::time_us::parse("2025-12-31T16:00:00.000003Z").unwrap();
        assert_eq!(timestamp(time), Some((time, "2026-01-01".into())));
        assert_eq!(time % 1_000_000, 3);
    }

    #[test]
    fn direct_trade_facts_preserve_unknown_zero_rebates_and_estimated_time() {
        let connection = Connection::open_in_memory().unwrap();
        connection.execute_batch(
            "CREATE TABLE execution_symbol_result(record_id INTEGER,path TEXT,map_key TEXT,ordinal INTEGER);
             CREATE TABLE business_trade_collection(record_id INTEGER,path TEXT,parent_path TEXT,state TEXT);
             CREATE TABLE business_trade(record_id INTEGER,collection_path TEXT,ordinal INTEGER,trade_time_us INTEGER,trade_price REAL,trade_volume REAL,order_id TEXT,extra TEXT,fee_currency TEXT);
             CREATE TABLE execution_symbol_sizing(record_id INTEGER,path TEXT,unit_multiplier REAL);
             CREATE TABLE execution_order(record_id INTEGER,path TEXT,order_id TEXT,ordinal INTEGER,direction TEXT);
             INSERT INTO execution_symbol_result VALUES(1,'/symbol_results/A','A',0);
             INSERT INTO business_trade_collection VALUES(1,'/symbol_results/A/trades','/symbol_results/A','array');
             INSERT INTO execution_symbol_sizing VALUES(1,'/symbol_results/A/sizing',2);
             INSERT INTO execution_order VALUES(1,'/symbol_results/A/orders','1',0,'buy');
             INSERT INTO business_trade VALUES
               (1,'/symbol_results/A/trades',0,NULL,101,3,'1','{\"commission\":0}','USD'),
               (1,'/symbol_results/A/trades',1,1767229200000000,99,1,'2','{\"commission\":-0.5,\"direction\":\"sell\"}','USD'),
               (1,'/symbol_results/A/trades',2,NULL,100,1,'3','{\"commission\":true}',NULL);"
        ).unwrap();
        let prices = std::collections::BTreeMap::from([(
            "A".into(),
            Prices {
                cost: Some(100.0),
                cost_source: Some("mid"),
                replay: Some(103.0),
            },
        )]);
        let trades = TradeReader::new(&connection)
            .unwrap()
            .read(1, 1767315600000000, &prices)
            .unwrap();
        assert_eq!(trades.len(), 3);
        assert_eq!(trades[0].value, Some(606.0));
        assert_eq!(trades[0].cost, Some(6.0));
        assert_eq!(trades[0].fee, Some(0.0));
        assert!(trades[0].estimated);
        assert_eq!(trades[0].day, "2026-01-02");
        assert_eq!(trades[1].cost, Some(2.0));
        assert_eq!(trades[1].fee, Some(-0.5));
        assert!(!trades[1].estimated);
        assert_eq!(trades[2].cost, None);
        assert_eq!(trades[2].fee, None);
    }
}
