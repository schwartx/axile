//! Frozen executable weights and units, without reconstructing input payloads.

use crate::fact_prices::{positive, Sizing};
use rusqlite::{Connection, Statement};
use std::collections::{BTreeMap, BTreeSet};

#[derive(serde::Serialize)]
#[serde(tag = "kind", content = "symbol", rename_all = "snake_case")]
pub(crate) enum TargetNote {
    CloseOnly(String),
    ConfirmedFlat(String),
    Held,
}

pub(crate) struct Targets {
    pub notes: Vec<TargetNote>,
    pub weights: BTreeMap<String, f64>,
    pub units: BTreeMap<String, f64>,
    pub quantities: BTreeMap<String, f64>,
}

pub(crate) struct SizingReader<'a> {
    statement: Statement<'a>,
}

impl<'a> SizingReader<'a> {
    pub(crate) fn new(connection: &'a Connection) -> rusqlite::Result<Self> {
        // Objects also store 'null' in invalid_value. Only an explicit JSON null
        // means native amounts when a conversion was recorded.
        Ok(Self { statement: connection.prepare(
            "SELECT s.map_key,z.sizing_mode,z.status,z.target_quantity,z.equity,
                z.unit_notional,z.reference_price,z.unit_multiplier,
                CASE WHEN c.node_kind='value' AND c.invalid_value='null' THEN 0
                     ELSE z.conversion_recorded END,c.rate,
                CASE WHEN z.status IS NOT 'SIZED' AND s.final_volume=0
                       AND json_type(s.audit_evidence,'$.unrecognized_fields.position_confirmed')='true'
                       AND json_extract(s.audit_evidence,'$.unrecognized_fields.expected_volume')=0
                THEN CASE
                    WHEN s.algorithm='POSITION-CONFIRMATION' AND s.status='NOOP'
                       AND s.target_volume IS NULL AND z.status IS NULL
                       AND NOT EXISTS(SELECT 1 FROM execution_order o WHERE o.record_id=s.record_id AND o.symbol=s.map_key)
                       AND NOT EXISTS(SELECT 1 FROM account_trade t WHERE t.account_id=e.account_id AND t.execution_id=e.execution_id AND t.symbol=s.map_key)
                     THEN 'confirmed'
                    WHEN s.status='PARTIAL' AND z.sizing_mode='quantity' AND z.status='UNAVAILABLE'
                       AND z.current_quantity=0 AND z.target_quantity IS NULL AND z.raw_quantity=s.target_volume
                       AND json_extract(s.audit_evidence,'$.unrecognized_fields.start_volume')*s.target_volume<0
                       AND z.unit_notional>0 AND abs(s.target_volume)*z.unit_notional<z.min_notional
                       AND EXISTS(SELECT 1 FROM account_trade t WHERE t.account_id=e.account_id AND t.execution_id=e.execution_id
                                  AND t.symbol=s.map_key AND t.trade_volume>0) THEN 'closed'
                END END
             FROM execution_symbol_result s JOIN executerecord e ON e.id=s.record_id
             LEFT JOIN execution_symbol_sizing z ON z.record_id=s.record_id AND z.path=s.path || '/sizing'
             LEFT JOIN execution_symbol_conversion c ON c.record_id=s.record_id AND c.path=z.path || '/value_conversion'
             WHERE s.record_id=?1 ORDER BY s.ordinal"
        )? })
    }

    pub(crate) fn read(
        &mut self,
        record: i64,
        closed: &BTreeSet<String>,
        prices: &BTreeMap<String, f64>,
        quantity_rebalance: bool,
    ) -> rusqlite::Result<Option<Targets>> {
        let mut result = Targets {
            notes: Vec::new(),
            weights: BTreeMap::new(),
            units: BTreeMap::new(),
            quantities: BTreeMap::new(),
        };
        let mut rows = self.statement.query([record])?;
        while let Some(row) = rows.next()? {
            let symbol: Option<String> = row.get(0)?;
            let Some(symbol) = symbol.filter(|symbol| !symbol.is_empty()) else {
                return Ok(None);
            };
            if closed.contains(&symbol) {
                continue;
            }
            // A confirmation is not a new instruction. In a reversal the close may
            // have filled even though the remaining opening leg was too small.
            if quantity_rebalance {
                match row.get::<_, Option<String>>(10)?.as_deref() {
                    Some("confirmed") => {
                        result.notes.push(TargetNote::ConfirmedFlat(symbol));
                        continue;
                    }
                    Some("closed") => {
                        result.notes.push(TargetNote::CloseOnly(symbol.clone()));
                        result.weights.insert(symbol.clone(), 0.0);
                        result.units.insert(symbol.clone(), 0.0);
                        result.quantities.insert(symbol, 0.0);
                        continue;
                    }
                    _ => {}
                }
            }
            let mode: Option<String> = row.get(1)?;
            let status: Option<String> = row.get(2)?;
            let quantity: Option<f64> = row.get(3)?;
            let mut sizing = Sizing {
                mode: mode.as_deref(),
                status: status.as_deref(),
                quantity,
                equity: row.get(4)?,
                notional: row.get(5)?,
                reference: row.get(6)?,
                multiplier: row.get(7)?,
                conversion: if row.get::<_, Option<bool>>(8)? == Some(true) {
                    Some(row.get(9)?)
                } else {
                    None
                },
            };
            if mode.as_deref() == Some("quantity") && positive(sizing.notional).is_none() {
                if let (Some(quantity), Some(multiplier), Some(rate)) = (
                    quantity
                        .filter(|v| v.is_finite() && *v != 0.0 && sizing.status == Some("SIZED")),
                    positive(sizing.multiplier),
                    positive(sizing.conversion.unwrap_or(Some(1.0))),
                ) {
                    let multiplier = multiplier * rate;
                    if let Some(&price) = prices.get(&symbol) {
                        sizing.reference = Some(price);
                        sizing.notional = Some(price * multiplier);
                    } else {
                        // The frozen quantity and sensitivity survive a missing valuation.
                        result.quantities.insert(symbol.clone(), quantity);
                        result.units.insert(symbol, quantity * multiplier);
                        continue;
                    }
                }
            }
            let Some((weight, units)) = sizing.weight_and_units() else {
                return Ok(None);
            };
            result.weights.insert(symbol.clone(), weight);
            result.units.insert(symbol.clone(), units);
            result
                .quantities
                .insert(symbol, quantity.expect("validated quantity"));
        }
        Ok((!result.units.is_empty()).then_some(result))
    }
}

#[cfg(test)]
mod tests {
    use crate::business_facts_ops::result_symbols::write_result_symbols;

    #[test]
    fn confirmed_close_keeps_other_targets_without_inventing_the_reverse_leg() {
        let db = crate::migrations::test_database();
        db.execute_batch(
            "INSERT INTO executerecord(id,account_id,is_success,created_at_us) VALUES(1,1,0,0)",
        )
        .unwrap();
        let result = serde_json::json!({"symbol_results":{
            "A":{"status":"PARTIAL","start_volume":2,"target_volume":-1,"final_volume":0,
                "position_confirmed":true,"expected_volume":0,"trades":[{"symbol":"A","trade_volume":2}],
                "sizing":{"sizing_mode":"quantity","status":"UNAVAILABLE","current_quantity":0,
                "raw_quantity":-1,"unit_notional":3,"min_notional":5}},
            "B":{"sizing":{"sizing_mode":"quantity","status":"SIZED","target_quantity":4,
                "equity":100,"unit_multiplier":1,"unit_notional":3}},
            "C":{"algorithm":"POSITION-CONFIRMATION","status":"NOOP","final_volume":0,
                "position_confirmed":true,"expected_volume":0,"sizing":null}
        }});
        write_result_symbols(&db, 1, &result).unwrap();
        db.execute_batch("UPDATE executerecord SET execution_id='case' WHERE id=1;
        INSERT INTO account_trade(account_id,execution_id,trade_key,symbol,trade_volume) VALUES(1,'case','1','A',2)").unwrap();
        let mut reader = super::SizingReader::new(&db).unwrap();
        let closed = Default::default();
        let prices = Default::default();
        let targets = reader.read(1, &closed, &prices, true).unwrap().unwrap();
        assert_eq!(targets.units, [("A".into(), 0.0), ("B".into(), 4.0)].into());
        db.execute("DELETE FROM account_trade", []).unwrap();
        assert!(reader.read(1, &closed, &prices, true).unwrap().is_none());
    }

    #[test]
    fn replay_distinguishes_missing_flat_and_converted_targets() {
        let db = crate::migrations::test_database();
        db.execute_batch(
            "INSERT INTO executerecord(id, account_id, is_success, created_at_us)
             VALUES (1,1,1,0), (2,1,1,0)",
        )
        .unwrap();
        let missing = serde_json::json!({"symbol_results":{"A":{}}});
        write_result_symbols(&db, 1, &missing).unwrap();
        let result = serde_json::json!({"symbol_results":{
            "A":{"sizing":{"sizing_mode":"weight","status":"SIZED","target_quantity":2,"equity":1000,
                "unit_multiplier":2,"unit_notional":200,"value_conversion":{"rate":10}}},
            "B":{"sizing":{"status":"SIZED","target_quantity":0,"equity":1000}},
            "C":{"sizing":{"sizing_mode":"quantity","status":"SIZED","target_quantity":2,"equity":1000,
                "unit_multiplier":2,"unit_notional":200,"reference_price":100,"value_conversion":{"rate":10}}}
        }});
        write_result_symbols(&db, 2, &result).unwrap();
        let mut reader = crate::fact_observation::ObservationReader::new(&db).unwrap();
        assert!(reader.read(1, 1).unwrap().target_units.is_none());
        let observation = reader.read(1, 2).unwrap();
        let units = observation.target_units.unwrap();
        assert_eq!(observation.target.unwrap()["A"], 0.4);
        assert_eq!(units["A"], 40.0);
        assert_eq!(units["B"], 0.0);
        assert_eq!(observation.prices["C"], 10.0);
        assert_eq!(units["C"], 40.0);
    }
}
