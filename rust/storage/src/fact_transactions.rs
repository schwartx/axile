//! Final symbol/side transaction rows derived from this execution's fills.

use crate::analysis::{finite, sql as sql_error};
use crate::error::AnalysisError;
use crate::fact_trades::Trade;
use rusqlite::{Connection, Statement};
use std::collections::BTreeMap;

pub(crate) struct TransactionReader<'a> {
    sizing: Statement<'a>,
}

impl<'a> TransactionReader<'a> {
    pub(crate) fn new(connection: &'a Connection) -> rusqlite::Result<Self> {
        Ok(Self { sizing: connection.prepare("SELECT s.map_key,z.current_quantity,z.target_quantity FROM execution_symbol_result s LEFT JOIN execution_symbol_sizing z ON z.record_id=s.record_id AND z.path=s.path || '/sizing' WHERE s.record_id=?1 ORDER BY s.ordinal")? })
    }

    pub(crate) fn read(
        &mut self,
        record: i64,
        fills: &[Trade],
    ) -> Result<Vec<serde_json::Value>, AnalysisError> {
        let sizing: BTreeMap<String, (Option<f64>, Option<f64>)> = self
            .sizing
            .query_map([record], |row| {
                Ok((row.get(0)?, (row.get(1)?, row.get(2)?)))
            })
            .map_err(sql_error)?
            .collect::<Result<_, _>>()
            .map_err(sql_error)?;
        let mut indices = BTreeMap::new();
        let mut groups: Vec<(&str, &str, Vec<&Trade>)> = Vec::new();
        for trade in fills.iter().filter(|trade| trade.quantity.is_some()) {
            let key = (trade.symbol.as_str(), trade.side.as_str());
            let index = indices.entry(key).or_insert_with(|| {
                groups.push((key.0, key.1, Vec::new()));
                groups.len() - 1
            });
            groups[*index].2.push(trade);
        }
        let mut output = Vec::new();
        for (symbol, side, trades) in groups {
            let mut quantity = -0.0;
            let mut amount = Some(-0.0);
            let mut reference = trades[0].reference;
            let mut time = trades[0].time;
            let mut end = time;
            let mut estimated = false;
            let mut summary = crate::cost_summary::Summary::empty();
            for &trade in &trades {
                let size = trade.quantity.unwrap();
                quantity += size;
                amount = amount
                    .zip(trade.price)
                    .map(|(sum, price)| sum + price * size);
                if trade.reference != reference {
                    reference = None;
                }
                time = time.min(trade.time);
                end = end.max(trade.time);
                estimated |= trade.estimated;
                summary.push(trade);
            }
            let price = amount.map(|sum| sum / quantity);
            let (before, target_quantity) = sizing.get(symbol).copied().unwrap_or_default();
            output.push(serde_json::json!({"symbol":symbol,"side":side,"quantity":quantity,"price":finite(price),"reference":finite(reference),"referenceSource":trades[0].reference_source,"time":time as f64 / 1000.0,"endTime":end as f64 / 1000.0,"timeEstimated":estimated,"before":before,"target":target_quantity,"summary":summary.output()}));
        }
        Ok(output)
    }
}
