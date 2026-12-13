//! Read only pricing columns, reusing a prepared statement for each execution.

use std::collections::BTreeMap;

use rusqlite::{Connection, Statement};

use crate::fact_prices::{cost_reference, replay_reference};

#[derive(Debug, PartialEq)]
pub(crate) struct Prices {
    pub cost: Option<f64>,
    pub cost_source: Option<&'static str>,
    pub replay: Option<f64>,
}

pub(crate) struct TickReader<'a> {
    statement: Statement<'a>,
    root_statement: Statement<'a>,
}

impl<'a> TickReader<'a> {
    pub(crate) fn new(connection: &'a Connection) -> rusqlite::Result<Self> {
        Ok(Self {
            statement: connection.prepare(
                "SELECT s.map_key,CASE WHEN json_type(t.bids,'$[0][0]') IN ('integer','real') THEN json_extract(t.bids,'$[0][0]') END,CASE WHEN json_type(t.asks,'$[0][0]') IN ('integer','real') THEN json_extract(t.asks,'$[0][0]') END,t.last_price,t.book_valid,t.path
                 FROM execution_symbol_result s
                 LEFT JOIN execution_symbol_tick t ON t.record_id=s.record_id
                     AND t.path=s.path || '/first_tick'
                 WHERE s.record_id=?1 AND s.path LIKE '/symbol_results/%'
                 ORDER BY s.ordinal",
            )?,
            root_statement: connection.prepare(
                "SELECT map_key,CASE WHEN json_type(bids,'$[0][0]') IN ('integer','real') THEN json_extract(bids,'$[0][0]') END,CASE WHEN json_type(asks,'$[0][0]') IN ('integer','real') THEN json_extract(asks,'$[0][0]') END,last_price,book_valid
                 FROM execution_symbol_tick WHERE record_id=?1 AND path LIKE '/first_ticks/%'
                 ORDER BY ordinal",
            )?,
        })
    }

    pub(crate) fn read(&mut self, record_id: i64) -> rusqlite::Result<BTreeMap<String, Prices>> {
        let mut values: BTreeMap<String, Prices> = self
            .root_statement
            .query_map([record_id], |row| {
                Ok((
                    row.get(0)?,
                    Prices {
                        cost: None,
                        cost_source: None,
                        replay: replay_reference(
                            row.get(1)?,
                            row.get(2)?,
                            row.get(3)?,
                            row.get(4)?,
                        ),
                    },
                ))
            })?
            .collect::<rusqlite::Result<_>>()?;
        let children: BTreeMap<String, Prices> = self
            .statement
            .query_map([record_id], |row| {
                let bid = row.get(1)?;
                let ask = row.get(2)?;
                let last = row.get(3)?;
                let (cost, cost_source) = cost_reference(bid, ask, last);
                let symbol: String = row.get(0)?;
                let replay = if row.get::<_, Option<String>>(5)?.is_some() {
                    replay_reference(bid, ask, last, row.get(4)?)
                } else {
                    values.get(&symbol).and_then(|prices| prices.replay)
                };
                Ok((
                    symbol,
                    Prices {
                        cost,
                        cost_source,
                        replay,
                    },
                ))
            })?
            .collect::<rusqlite::Result<_>>()?;
        values.extend(children);
        Ok(values)
    }
}
