//! Reconcile a missing CTP observation against the next broker snapshot.
//! Keep this derived equity out of execution facts and the live account.
use super::{
    adjacent, execution, external_position, reconcile, snapshot, Execution, Leg, Snapshot, Totals,
};
use crate::analysis::external;
use axile_accounting::{AccountLedger, Leg as LedgerLeg, Offset, Position, Quote};
use rusqlite::{params, Connection};
use std::collections::BTreeMap;

pub(crate) fn equity(
    c: &Connection,
    account: i64,
    record: i64,
    at: i64,
) -> Result<Option<f64>, String> {
    // A terminated command can have no channel on either the result or its frozen input.
    let ctp: bool = c
        .query_row(
            "SELECT a.trade_channel='ctp' AND coalesce(e.channel_type,a.trade_channel)='ctp'
             FROM executerecord e JOIN account a ON a.id=e.account_id WHERE a.id=?1 AND e.id=?2",
            (account, record),
            |r| r.get(0),
        )
        .map_err(|e| e.to_string())?;
    if !ctp {
        return Ok(None);
    }
    let Some(before) = snapshot(c, record, true).map_err(|e| e.to_string())? else {
        return Ok(None);
    };
    if !before.complete || before.currency != "CNY" || before.time >= at {
        return Ok(None);
    }
    let Some(after) = adjacent(c, account, at, false).map_err(|e| e.to_string())? else {
        return Ok(None);
    };
    if !after.complete || after.currency != before.currency || after.day != before.day {
        return Ok(None);
    }
    let ambiguous: bool = c.query_row(
        "SELECT EXISTS(SELECT 1 FROM executerecord WHERE account_id=?1 AND id!=?2 AND created_at_us BETWEEN ?3 AND ?4)
         OR EXISTS(SELECT 1 FROM account_cash_flow WHERE account_id=?1 AND status='active' AND occurred_at_us BETWEEN ?3 AND ?4)
         OR EXISTS(SELECT 1 FROM account_trade t JOIN executerecord e ON t.account_id=e.account_id AND t.execution_id=e.execution_id WHERE e.id=?2 AND (trade_time_us IS NULL OR trade_time_us<=?3 OR trade_time_us>?5))",
        params![account,record,before.time,after.time,at],|r| r.get(0)
    ).map_err(|e| e.to_string())?;
    if ambiguous {
        return Ok(None);
    }
    let Some(mut fills) = execution(c, record).map_err(|e| e.to_string())? else {
        return Ok(None);
    };
    let trades = external::saved(c, account, before.time, at).map_err(|e| e.error)?;
    if !include_external(&mut fills, &after, trades) {
        return Ok(None);
    }
    let marks = if after
        .positions
        .values()
        .flatten()
        .any(|row| row.volume > 0.)
    {
        marks(c, account, record, at).map_err(|e| e.to_string())?
    } else {
        BTreeMap::new()
    };
    Ok(replay(&before, &after, &fills, &marks))
}

fn include_external(fills: &mut Execution, after: &Snapshot, trades: Vec<external::Trade>) -> bool {
    if !fills.day.is_empty() && fills.day != after.day {
        return false;
    }
    for trade in trades {
        if trade.settlement_day.is_some() {
            continue;
        }
        let opening = trade.offset == "0";
        let Some(key) = external_position(after, &trade, opening) else {
            return false;
        };
        if trade.key.split(':').nth(1) != Some(after.day.as_str())
            || !matches!(trade.offset.as_str(), "0" | "1" | "3" | "4")
        {
            return false;
        }
        let leg = fills.legs.entry((key, opening)).or_default();
        leg.quantity += trade.volume;
        leg.turnover += trade.volume * trade.price;
    }
    true
}

// First ticks from earlier in the execution and later snapshot prices are not marks at completion.
fn marks(
    c: &Connection,
    account: i64,
    record: i64,
    at: i64,
) -> rusqlite::Result<BTreeMap<String, f64>> {
    let mut query = c.prepare_cached(
        "SELECT symbol,last_price FROM (SELECT symbol,last_price FROM execution_symbol_tick
         WHERE record_id=?1 AND symbol IS NOT NULL AND last_price>0 AND book_valid IS NOT 0
         AND timestamp_us BETWEEN ?2/1000000*1000000 AND ?2 ORDER BY timestamp_us,ordinal)
         UNION ALL SELECT symbol,price FROM account_manual_quote WHERE account_id=?3 AND observed_at_us=?2"
    )?;
    let rows = query.query_map(params![record, at, account], |row| {
        Ok((row.get(0)?, row.get(1)?))
    })?;
    rows.collect()
}

struct Marks {
    unit: f64,
    at_execution: f64,
    at_snapshot: f64,
}

fn replay(
    b: &Snapshot,
    a: &Snapshot,
    fills: &Execution,
    marks: &BTreeMap<String, f64>,
) -> Option<f64> {
    let fee = a.commission? - b.commission?;
    if fee < 0. || fills.legs.is_empty() {
        return None;
    }
    let mut ledger = AccountLedger::new(b.equity? - fee, Vec::with_capacity(a.positions.len()));
    let empty = Leg::default();
    for (key, row) in &a.positions {
        let previous = b
            .positions
            .get(key)
            .copied()
            .unwrap_or_else(|| Some(Totals::default()))?;
        let current = (*row)?;
        let open = fills.legs.get(&(key.clone(), true)).unwrap_or(&empty);
        let close = fills.legs.get(&(key.clone(), false)).unwrap_or(&empty);
        if !reconcile(b, a, key, open, close).0 {
            return None;
        }
        if previous.volume == 0. && open.quantity == 0. {
            continue;
        }
        let unit = current
            .multiplier
            .or(previous.multiplier)
            .filter(|n| *n > 0.)?;
        let sign = if key.long { 1 } else { -1 };
        let (at_execution, at_snapshot) = if current.volume == 0. {
            (0., 0.)
        } else {
            let (cost, profit) = current.valuation?;
            (
                *marks.get(&key.symbol)?,
                (cost + f64::from(sign) * profit) / (current.volume * unit),
            )
        };
        // 每个交易所、投保标志和方向独立入账，同名合约的核对价格可能不同。
        let mut leg = LedgerLeg {
            symbol: key.symbol.clone(),
            sign,
            position: previous.book(sign)?,
            data: Marks {
                unit,
                at_execution,
                at_snapshot,
            },
        };
        if open.quantity > 0. {
            leg.position = leg.filled(
                open.quantity,
                open.turnover / open.quantity,
                Offset::Open { today: true },
            )?;
        }
        if close.quantity > 0. {
            leg.position = leg.filled(
                close.quantity,
                close.turnover / close.quantity,
                Offset::AutoClose { strict: false },
            )?;
        }
        ledger.legs.push(leg);
    }
    let covered = b
        .positions
        .keys()
        .chain(fills.legs.keys().map(|(key, _)| key))
        .all(|k| a.positions.contains_key(k));
    if !covered {
        return None;
    }
    let equity_at = |price: fn(&Marks) -> f64| {
        ledger
            .mark(
                |leg| Quote::priced(price(&leg.data), leg.data.unit),
                |_, _| {},
            )
            .equity
    };
    let check = equity_at(|m| m.at_snapshot)?;
    if !super::close(check, a.equity?) {
        return None;
    }
    equity_at(|m| m.at_execution)
}

impl Totals {
    fn book(self, sign: i8) -> Option<Position> {
        if self.volume == 0. {
            return Some(Position::from_average(0., 0., 0., None));
        }
        // Broker balance includes position profit. A cached display quote can have a different basis.
        let (cost, profit) = self.valuation?;
        Some(Position::from_snapshot(
            axile_accounting::Snapshot {
                qty: self.volume,
                today: 0.,
                cost: Some(cost),
                previous_settlement: None,
                price: None,
                profit: Some(profit),
            },
            sign,
        ))
    }
}
