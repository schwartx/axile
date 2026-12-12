//! Derive one replay observation from canonical business facts.

use crate::{
    fact_prices::positive, fact_sizing::SizingReader, fact_ticks::TickReader, replay::Observation,
};
use rusqlite::{params, Connection, OptionalExtension, Statement};
use std::collections::{BTreeMap, BTreeSet};

pub(crate) struct ObservationReader<'a> {
    header: Statement<'a>,
    target: Statement<'a>,
    snapshot: Statement<'a>,
    snapshot_weights: Statement<'a>,
    closed_symbols: Statement<'a>,
    assets: Statement<'a>,
    ticks: TickReader<'a>,
    sizing_quotes: Statement<'a>,
    reference_quotes: Statement<'a>,
    corrections: Statement<'a>,
    originals: bool,
    position_quotes: Statement<'a>,
    sizing: SizingReader<'a>,
}

impl<'a> ObservationReader<'a> {
    pub(crate) fn new(connection: &'a Connection) -> rusqlite::Result<Self> {
        Ok(Self {
            header: connection.prepare(
                "SELECT e.execution_id,e.created_at_us,e.execution_kind,i.id,i.curr_target_state,i.target_mode,
                    e.task_status IS 'TERMINATED', e.display_status IS 'FAILED' AND e.input_id IS NULL,
                    CASE WHEN e.reason_code='COMMON.SESSION.CLOSED'
                         AND ((e.display_status='NOOP' AND e.is_success=1)
                              OR (e.display_status='BLOCKED' AND e.task_status='SKIPPED'))
                         AND NOT EXISTS(SELECT 1 FROM execution_order WHERE record_id=e.id AND path='/orders')
                         AND NOT EXISTS(SELECT 1 FROM business_trade WHERE record_id=e.id AND collection_path='/trades')
                    THEN (SELECT count(*) FROM execution_symbol_result WHERE record_id=e.id) END
                 FROM executerecord e LEFT JOIN execution_input i ON i.id=e.input_id AND i.account_id=e.account_id
                 WHERE e.id=?1 AND e.account_id=?2",
            )?,
            target: connection.prepare("SELECT map_key,value FROM execution_input_target WHERE input_id=?1 AND role='curr_target' ORDER BY map_key")?,
            snapshot: connection.prepare("SELECT id,normalized_weights_kind,target_mode FROM target_weight_snapshot WHERE account_id=?1 AND execution_id=?2 ORDER BY id DESC LIMIT 1")?,
            snapshot_weights: connection.prepare("SELECT map_key,value FROM target_weight_snapshot_weight WHERE snapshot_id=?1 AND role='normalized_weights' ORDER BY map_key")?,
            closed_symbols: connection.prepare(
                "SELECT s.map_key FROM execution_symbol_result s
                 WHERE s.record_id=?1 AND s.map_key!='' AND s.reason_code='COMMON.SESSION.CLOSED'
                   AND s.status IN ('NOOP','BLOCKED')
                   AND NOT EXISTS(SELECT 1 FROM execution_order o WHERE o.record_id=s.record_id AND o.path=s.path || '/orders')
                   AND NOT EXISTS(SELECT 1 FROM business_trade t WHERE t.record_id=s.record_id AND t.collection_path=s.path || '/trades')",
            )?,
            assets: connection.prepare("SELECT a.total_asset FROM business_asset_binding b JOIN business_asset_snapshot a ON a.asset_id=b.asset_id WHERE b.record_id=?1 AND b.path='/account_assets' AND a.observation_valid=1
                 UNION ALL SELECT a.total_asset FROM execution_asset_reference ref
                 JOIN executerecord e ON e.id=ref.record_id
                 JOIN account_asset_snapshot s ON s.id=ref.snapshot_id AND s.account_id=e.account_id
                 JOIN business_asset_snapshot a ON a.asset_id=s.asset_fact_id
                 WHERE ref.record_id=?1 AND a.observation_valid=1")?,
            ticks: TickReader::new(connection)?,
            originals: false,
            corrections: connection.prepare(
                "SELECT symbol,price FROM account_manual_quote WHERE account_id=?1 AND observed_at_us=?2
                 UNION ALL SELECT NULL,total_asset FROM account_manual_asset WHERE account_id=?1 AND observed_at_us=?2"
            )?,
            sizing_quotes: connection.prepare(
                "SELECT s.map_key,z.reference_price FROM execution_symbol_result s
                 JOIN execution_symbol_sizing z ON z.record_id=s.record_id AND z.path=s.path || '/sizing'
                 WHERE s.record_id=?1 AND z.sizing_mode='quantity' AND z.status='SIZED' AND z.reference_price>0",
            )?,
            reference_quotes: connection.prepare(
                "SELECT q.key, json_extract(q.value,'$.price')
                 FROM execution_extension e, json_each(e.extra,'$.replay_reference_quotes') q
                 WHERE e.record_id=?1 AND q.type='object'
                   AND json_type(q.value,'$.price') IN ('integer','real')
                   AND json_extract(q.value,'$.timestamp')>0",
            )?,
            position_quotes: connection.prepare(
                "SELECT p.symbol,json_extract(p.extra,'$.last_price')
                 FROM executerecord e
                 JOIN business_asset_snapshot a ON a.input_id=e.input_id AND a.path='/before_account_assets'
                 JOIN business_asset_position p ON p.asset_id=a.asset_id
                 JOIN execution_symbol_result s ON s.record_id=e.id AND s.map_key=p.symbol
                 JOIN execution_symbol_sizing z ON z.record_id=s.record_id AND z.path=s.path || '/sizing'
                 WHERE e.id=?1 AND e.channel_type='ctp' AND a.source='real' AND a.observation_valid=1
                   AND s.status='NOOP' AND z.sizing_mode='quantity' AND z.status='SIZED'
                   AND z.target_quantity=z.current_quantity AND z.target_quantity<>0 AND z.unit_notional IS NULL
                   AND json_extract(p.extra,'$.valuation_source')='ctp_last_price'
                   AND json_extract(p.extra,'$.valuation_reference')=0
                   AND json_type(p.extra,'$.quote_timestamp')='integer'
                   AND json_extract(p.extra,'$.quote_timestamp')>0
                   AND json_type(p.extra,'$.last_price') IN ('real','integer')",
            )?,
            sizing: SizingReader::new(connection)?,
        })
    }

    pub(crate) fn read(&mut self, account: i64, record: i64) -> Result<Observation, String> {
        let (
            execution_id,
            created_at,
            kind,
            input_id,
            target_state,
            target_mode,
            terminated,
            failed_before_input,
            closed_count,
        ) = self
            .header
            .query_row(params![record, account], |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, Option<String>>(5)?,
                    row.get::<_, bool>(6)?,
                    row.get::<_, bool>(7)?,
                    row.get::<_, Option<usize>>(8)?,
                ))
            })
            .map_err(|error| error.to_string())?;
        let closed_symbols = if terminated {
            BTreeSet::new()
        } else {
            self.closed_symbols
                .query_map([record], |row| row.get(0))
                .map_err(|error| error.to_string())?
                .collect::<rusqlite::Result<BTreeSet<String>>>()
                .map_err(|error| error.to_string())?
        };
        let session_closed = !terminated && closed_count == Some(closed_symbols.len());
        let mut quantity_target = target_mode.as_deref() == Some("quantity");
        let mut target_weight = if target_state.as_deref() == Some("value")
            && target_mode.as_deref().unwrap_or("weight") == "weight"
        {
            weights(&mut self.target, input_id.as_deref().unwrap_or_default())?
        } else {
            None
        };
        if target_weight.is_none() {
            if let Some(execution) = &execution_id {
                let snapshot = self
                    .snapshot
                    .query_row(params![account, execution], |row| {
                        Ok((
                            row.get::<_, i64>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                        ))
                    })
                    .optional()
                    .map_err(|error| error.to_string())?;
                if let Some((id, state, mode)) = snapshot {
                    quantity_target |= mode == "quantity";
                    if state == "mapping" && mode == "weight" {
                        target_weight = weights(&mut self.snapshot_weights, id)?;
                    }
                }
            }
        }
        let mut position_quotes = BTreeMap::new();
        if quantity_target && !session_closed && !terminated {
            let quotes = self
                .position_quotes
                .query_map([record], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, f64>(1)?))
                })
                .map_err(|error| error.to_string())?;
            for quote in quotes {
                let (symbol, price) = quote.map_err(|error| error.to_string())?;
                if !closed_symbols.contains(&symbol) && positive(Some(price)).is_some() {
                    position_quotes.insert(symbol, price);
                }
            }
        }
        let mut prices: BTreeMap<_, _> = self
            .ticks
            .read(record)
            .map_err(|error| error.to_string())?
            .into_iter()
            .filter_map(|(symbol, prices)| prices.replay.map(|price| (symbol, price)))
            .collect();
        for statement in [&mut self.sizing_quotes, &mut self.reference_quotes] {
            for quote in statement
                .query_map([record], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, f64>(1)?))
                })
                .map_err(|e| e.to_string())?
            {
                let (symbol, price) = quote.map_err(|e| e.to_string())?;
                if positive(Some(price)).is_some() {
                    prices.entry(symbol).or_insert(price);
                }
            }
        }
        for (symbol, price) in position_quotes {
            prices.entry(symbol).or_insert(price);
        }
        let mut corrected_asset = None;
        if !self.originals {
            let mut rows = self
                .corrections
                .query(params![account, created_at])
                .map_err(|e| e.to_string())?;
            while let Some(row) = rows.next().map_err(|e| e.to_string())? {
                let value = row.get::<_, f64>(1).map_err(|e| e.to_string())?;
                if let Some(symbol) = row.get::<_, Option<String>>(0).map_err(|e| e.to_string())? {
                    prices.insert(symbol, value);
                } else {
                    corrected_asset = Some(value);
                }
            }
        }
        let sizing = self
            .sizing
            .read(record, &closed_symbols, &prices)
            .map_err(|error| error.to_string())?;
        if quantity_target {
            target_weight = sizing.as_ref().map(|sizing| sizing.weights.clone());
        }
        let (mut target, mut target_units, mut target_quantities) = match sizing {
            Some(sizing) => (
                Some(sizing.weights),
                Some(sizing.units),
                Some(sizing.quantities),
            ),
            None => (target_weight.clone(), None, None),
        };
        if kind.as_deref() == Some("clear_positions") {
            target = Some(BTreeMap::new());
            target_weight = Some(BTreeMap::new());
            target_units = Some(BTreeMap::new());
            target_quantities = Some(BTreeMap::new());
        }
        let sizing_fallback = target_units.is_none()
            && target_weight
                .as_ref()
                .is_some_and(|weights| !weights.is_empty());
        let asset: Option<f64> = self
            .assets
            .query_row([record], |row| row.get(0))
            .optional()
            .map_err(|error| error.to_string())?
            .flatten();
        Ok(Observation {
            id: record,
            execution_id,
            time: created_at,
            asset: corrected_asset.or(asset).filter(|value| value.is_finite()),
            carry_forward: failed_before_input && target.is_none() && target_weight.is_none(),
            target,
            target_weight,
            target_units,
            target_quantities,
            sizing_fallback,
            quantity_target,
            prices,
            closed_symbols,
            session_closed,
        })
    }
}

/// SQLite sorts and deduplicates scalars in its bounded, disk-backed temporary store.
pub(crate) fn scan(
    connection: &Connection,
    account: i64,
    start: i64,
    consume: impl FnMut(Observation) -> Result<(), String>,
) -> Result<(), String> {
    scan_with_reader(connection, account, start, false, consume)
}

pub(crate) fn scan_with_reader(
    connection: &Connection,
    account: i64,
    start: i64,
    originals: bool,
    mut consume: impl FnMut(Observation) -> Result<(), String>,
) -> Result<(), String> {
    let mut statement = connection
        .prepare(
            "WITH times AS MATERIALIZED (
                 SELECT id,created_at_us AS time FROM executerecord WHERE account_id=?1 AND result_staged=0
             ) SELECT max(id) FROM times WHERE time>=?2 GROUP BY time ORDER BY time",
        )
        .map_err(|error| error.to_string())?;
    let mut rows = statement
        .query(params![account, start])
        .map_err(|error| error.to_string())?;
    let mut reader = ObservationReader::new(connection).map_err(|error| error.to_string())?;
    reader.originals = originals;
    while let Some(row) = rows.next().map_err(|error| error.to_string())? {
        let id: i64 = row.get(0).map_err(|error| error.to_string())?;
        consume(reader.read(account, id)?)?;
    }
    Ok(())
}

fn weights(
    statement: &mut Statement<'_>,
    owner: impl rusqlite::ToSql,
) -> Result<Option<BTreeMap<String, f64>>, String> {
    let mut values = BTreeMap::new();
    let mut rows = statement
        .query([owner])
        .map_err(|error| error.to_string())?;
    while let Some(row) = rows.next().map_err(|error| error.to_string())? {
        let symbol: String = row.get(0).map_err(|error| error.to_string())?;
        let value: Option<f64> = row.get(1).map_err(|error| error.to_string())?;
        let Some(value) = value.filter(|value| value.is_finite()) else {
            return Ok(None);
        };
        if symbol.is_empty() {
            return Ok(None);
        }
        values.insert(symbol, value);
    }
    Ok(Some(values))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn production_performance_reads_business_facts_without_replay_tables() {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(concat!(
                include_str!("migrations/cash_flows.sql"),
                include_str!("migrations/manual_quotes.sql"),
                include_str!("migrations/manual_assets.sql")
            ))
            .unwrap();
        crate::calendar::register_time_function(&connection).unwrap();
        connection.execute_batch(
            "CREATE TABLE account_asset_snapshot(id INTEGER PRIMARY KEY,account_id INTEGER,asset_fact_id TEXT);
             CREATE TABLE executerecord(id INTEGER PRIMARY KEY,account_id INTEGER,execution_id TEXT,created_at_us INTEGER,execution_kind TEXT,input_id TEXT,result_staged INTEGER DEFAULT 0,task_status TEXT,display_status TEXT,is_success INTEGER,reason_code TEXT,channel_type TEXT);
             CREATE TABLE execution_input(id TEXT,account_id INTEGER,curr_target_state TEXT,target_mode TEXT);
             CREATE TABLE execution_input_target(input_id TEXT,role TEXT,map_key TEXT,value REAL);
             CREATE TABLE target_weight_snapshot(target_mode TEXT NOT NULL DEFAULT 'weight',id INTEGER,account_id INTEGER,execution_id TEXT,normalized_weights_kind TEXT);
             CREATE TABLE target_weight_snapshot_weight(snapshot_id INTEGER,role TEXT,map_key TEXT,value REAL);
             CREATE TABLE business_asset_binding(record_id INTEGER,path TEXT,asset_id TEXT);
             CREATE TABLE business_asset_snapshot(asset_id TEXT,total_asset REAL,observation_valid INTEGER,input_id TEXT,path TEXT,source TEXT);
             CREATE TABLE business_asset_position(asset_id TEXT,symbol TEXT,extra JSON);
             CREATE TABLE execution_symbol_result(record_id INTEGER,path TEXT,map_key TEXT,ordinal INTEGER,status TEXT,reason_code TEXT);
             CREATE TABLE execution_order(record_id INTEGER,path TEXT);
             CREATE TABLE business_trade(record_id INTEGER,collection_path TEXT);
             CREATE TABLE execution_extension(record_id INTEGER,extra JSON);
             CREATE TABLE execution_symbol_tick(record_id INTEGER,path TEXT,map_key TEXT,ordinal INTEGER,bids JSON,asks JSON,last_price REAL,book_valid INTEGER);
             CREATE TABLE execution_symbol_sizing(record_id INTEGER,path TEXT,sizing_mode TEXT,status TEXT,target_quantity REAL,equity REAL,unit_notional REAL,reference_price REAL,unit_multiplier REAL,conversion_recorded INTEGER,current_quantity REAL);
             CREATE TABLE execution_symbol_conversion(record_id INTEGER,path TEXT,rate REAL,invalid_value TEXT);
             INSERT INTO executerecord(id,account_id,execution_id,created_at_us,execution_kind,input_id) VALUES(1,7,'one',1767229200000000,'clear_positions',NULL),(2,7,'two',1767315600000000,'clear_positions',NULL);
             INSERT INTO business_asset_binding VALUES(1,'/account_assets','a'),(2,'/account_assets','b');
             INSERT INTO business_asset_snapshot(asset_id,total_asset,observation_valid) VALUES('a',1000,1),('b',1100,1);"
        ).unwrap();
        let result = crate::performance::performance(
            &connection,
            &crate::performance::PerformanceRequest {
                account_id: 7,
                range: Some("all"),
                include_backtest: true,
                include_metadata: false,
                require_observation_facts: false,
                expected_source_version: crate::performance::SourceVersionCheck::Skip,
                backtest_fee_rate: 0.0,
            },
        )
        .unwrap();
        assert!(result.to_string().contains("1100"));
        let observation = ObservationReader::new(&connection)
            .unwrap()
            .read(7, 1)
            .unwrap();
        assert_eq!(observation.target, Some(BTreeMap::new()));
        assert_eq!(observation.target_units, Some(BTreeMap::new()));
        assert!(!observation.sizing_fallback);
        assert!(ObservationReader::new(&connection)
            .unwrap()
            .read(8, 1)
            .is_err());
    }
}
