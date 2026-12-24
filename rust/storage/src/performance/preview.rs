//! Read-only fee trial. Use the same execution order, live equity events and
//! independent ledgers as the published book. Only the output is windowed.
use super::{
    incremental::{empty_runtime, error},
    *,
};
use crate::{
    analysis::{self, sql, State},
    error::AnalysisError,
};

fn book(runtime: &RangeState, target: bool) -> &Participants {
    if target {
        &runtime.target
    } else {
        &runtime.executable
    }
}

pub(crate) fn replay(
    c: &Connection,
    state: &mut State,
    fee: f64,
    symbol: Option<&str>,
    target: bool,
) -> Result<(Vec<Value>, Vec<(i64, f64)>), AnalysisError> {
    let id = state.account_id;
    let start = state.baseline_time.unwrap_or(i64::MIN);
    let mut runtime = empty_runtime(fee, i64::MIN)?;
    let mut reader = crate::fact_observation::ObservationReader::new(c).map_err(sql)?;
    let mut equity = equity_statement(c).map_err(sql)?;
    let mut events = EquityEvents::new(c, &mut equity, id, i64::MIN, i64::MAX).map_err(sql)?;
    let mut stmt = c
        .prepare(
            "SELECT record_id FROM analysis_observation
        WHERE account_id=?1 AND record_id IS NOT NULL ORDER BY observed_at_us",
        )
        .map_err(sql)?;
    let records = stmt.query_map([id], |r| r.get::<_, i64>(0)).map_err(sql)?;
    let mut opening = [None, None];
    let mut samples = Vec::new();
    let mut gross = 0.;
    for record in records {
        let item = reader.read(id, record.map_err(sql)?).map_err(error)?;
        while let Some(event) = events.before(Some(item.time)).map_err(sql)? {
            runtime.push_equity(event).map_err(error)?;
        }
        let holding = symbol.and_then(|key| {
            book(&runtime, target)
                .ledger
                .as_ref()?
                .positions
                .get(key)
                .copied()
        });
        runtime.push(&item, fee, true).map_err(error)?;
        if item.time <= start {
            opening = [runtime.executable.capital(), runtime.target.capital()];
        }
        if let Some(key) = symbol.filter(|_| item.time > start) {
            let book = book(&runtime, target);
            let Some(ledger) = book.ledger.as_ref().filter(|l| l.initialized) else {
                continue;
            };
            if samples.is_empty() && book.start.is_some_and(|t| t <= start) {
                samples.push((start, 0.));
            }
            if let Some(old) = holding {
                // Skipped observations leave the mark unchanged. A liquidation
                // removes the holding after settling it at the execution price.
                let mark = ledger
                    .positions
                    .get(key)
                    .map(|h| h.mark)
                    .or_else(|| item.prices.get(key).copied());
                if let Some(mark) = mark {
                    gross += old.units * (mark - old.mark);
                }
            }
            samples.push((item.time, gross));
        }
    }
    while let Some(event) = events.before(None).map_err(sql)? {
        runtime.push_equity(event).map_err(error)?;
    }
    if state.anchor.is_some() {
        analysis::window::set_anchor(state, start, opening[0], opening[1]);
    }
    let result = runtime.finish(&Value::Null, 0, true, None).map_err(error)?;
    let daily = result
        .points
        .into_iter()
        .skip(1)
        .filter(|p| p.observed_at >= start)
        .map(|p| serde_json::to_value(p).map_err(error))
        .collect::<Result<_, _>>()?;
    Ok((daily, samples))
}
