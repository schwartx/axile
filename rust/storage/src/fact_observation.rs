//! Derive one replay observation from canonical business facts.

use crate::{
    fact_prices::positive,
    fact_sizing::{SizingReader, TargetNote},
    fact_ticks::TickReader,
    replay::Observation,
};
use rusqlite::{params, Connection, OptionalExtension, Statement};
use std::collections::{BTreeMap, BTreeSet};

pub(crate) struct ObservationReader<'a> {
    connection: &'a Connection,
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
            connection,
            header: connection.prepare(
                "SELECT e.execution_id,e.created_at_us,e.execution_kind,i.id,i.curr_target_state,i.target_mode,
                    e.task_status IS 'TERMINATED', e.display_status IS 'FAILED' AND e.input_id IS NULL,
                    CASE WHEN e.reason_code='COMMON.SESSION.CLOSED'
                         AND ((e.display_status='NOOP' AND e.is_success=1)
                              OR (e.display_status='BLOCKED' AND e.task_status='SKIPPED'))
                         AND NOT EXISTS(SELECT 1 FROM execution_order WHERE record_id=e.id AND path='/orders')
                         AND NOT EXISTS(SELECT 1 FROM business_trade WHERE record_id=e.id AND collection_path='/trades')
                    THEN (SELECT count(*) FROM execution_symbol_result WHERE record_id=e.id) END,
                    e.display_status IS 'BLOCKED' AND e.reason_code IS 'COMMON.POSITION.UNCONFIRMED'
                      AND NOT EXISTS(SELECT 1 FROM execution_order WHERE record_id=e.id)
                      AND NOT EXISTS(SELECT 1 FROM business_trade WHERE record_id=e.id)
                      AND NOT EXISTS(SELECT 1 FROM execution_symbol_result s WHERE s.record_id=e.id
                          AND (s.status IS NOT 'BLOCKED' OR s.reason_code IS NOT 'COMMON.POSITION.UNCONFIRMED')),
                    coalesce(a.trade_channel,e.channel_type,'')
                 FROM executerecord e LEFT JOIN account a ON a.id=e.account_id
                 LEFT JOIN execution_input i ON i.id=e.input_id AND i.account_id=e.account_id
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
            assets: connection.prepare("SELECT a.total_asset,cast(json_extract(a.extra,'$.trading_day') as text) FROM business_asset_binding b JOIN business_asset_snapshot a ON a.asset_id=b.asset_id WHERE b.record_id=?1 AND b.path='/account_assets' AND a.observation_valid=1
                 UNION ALL SELECT a.total_asset,cast(json_extract(a.extra,'$.trading_day') as text) FROM execution_asset_reference ref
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
                "SELECT s.map_key, CASE WHEN c.node_kind='object' THEN z.reference_price/c.rate
                                         ELSE z.reference_price END
                 FROM execution_symbol_result s
                 JOIN execution_symbol_sizing z ON z.record_id=s.record_id AND z.path=s.path || '/sizing'
                 LEFT JOIN execution_symbol_conversion c ON c.record_id=z.record_id AND c.path=z.path || '/value_conversion'
                 WHERE s.record_id=?1 AND z.sizing_mode='quantity' AND z.status='SIZED' AND z.reference_price>0
                   AND (c.node_kind IS NOT 'object' OR c.rate>0)",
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
        self.reviewed(account, record).map(|(item, _)| item)
    }

    pub(crate) fn reviewed(
        &mut self,
        account: i64,
        record: i64,
    ) -> Result<(Observation, Vec<TargetNote>), String> {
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
            position_blocked,
            channel,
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
                    row.get::<_, bool>(9)?,
                    row.get::<_, String>(10)?,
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
        let quantity_rebalance =
            quantity_target && kind.as_deref() == Some("rebalance") && !terminated;
        let sizing = self
            .sizing
            .read(record, &closed_symbols, &prices, quantity_rebalance)
            .map_err(|error| error.to_string())?;
        if quantity_target {
            target_weight = sizing.as_ref().map(|sizing| sizing.weights.clone());
        }
        let (mut target, mut target_units, mut target_quantities, mut notes) = match sizing {
            Some(sizing) => (
                Some(sizing.weights),
                Some(sizing.units),
                Some(sizing.quantities),
                sizing.notes,
            ),
            None => (target_weight.clone(), None, None, Vec::new()),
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
        let (asset, raw_day): (Option<f64>, Option<String>) = self
            .assets
            .query_row([record], |row| Ok((row.get(0)?, row.get(1)?)))
            .optional()
            .map_err(|error| error.to_string())?
            .unwrap_or_default();
        let trading_day =
            crate::calendar::trading_day(self.connection, &channel, created_at, raw_day.as_deref())
                .map_err(|e| e.to_string())?
                .map(|day| day.to_string());
        let mut asset = corrected_asset.or(asset);
        if asset.is_none() && !self.originals && input_id.is_some() {
            asset = crate::ctp_fees::reconstruction::equity(
                self.connection,
                account,
                record,
                created_at,
            )?;
        }
        // No order was sent. Mark the simulated holdings without replacing them
        // with the live position or charging another rebalance.
        let held = quantity_rebalance && position_blocked && target_units.is_none();
        if held {
            notes.push(TargetNote::Held);
        }
        Ok((
            Observation {
                id: record,
                execution_id,
                time: created_at,
                trading_day,
                asset: asset.filter(|value| value.is_finite()),
                carry_forward: held
                    || (failed_before_input && target.is_none() && target_weight.is_none()),
                target,
                target_weight,
                target_units,
                target_quantities,
                sizing_fallback,
                quantity_target,
                prices,
                closed_symbols,
                session_closed,
            },
            notes,
        ))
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
