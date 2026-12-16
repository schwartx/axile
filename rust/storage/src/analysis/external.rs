//! Account-level fills supplement analysis only. Never rewrite an execution.
use super::{failure, settlement::trade_key, sql, State};
use crate::{error::AnalysisError, time_us};
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

#[derive(Serialize, Deserialize)]
pub(crate) struct Trade {
    pub key: String,
    pub time: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settlement_day: Option<String>,
    pub symbol: String,
    pub exchange: String,
    pub direction: String,
    pub offset: String,
    #[serde(default)]
    pub hedge: Option<String>,
    pub order_sys_id: Option<String>,
    pub volume: f64,
    pub price: f64,
    pub multiplier: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history: Option<HistoryFill>,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct HistoryFill {
    pub record_id: i64,
    pub trade_id: String,
    pub fee: f64,
    pub fee_currency: String,
    pub realized: f64,
    pub price_currency: String,
    pub value_currency: String,
    pub rate: f64,
}

// Only orders without canonical fills need a channel lookup.
pub(super) fn order_gaps(c: &Connection, s: &State) -> Result<Value, AnalysisError> {
    let (Some(start), Some(end)) = (s.baseline_time, s.last_time) else {
        return Ok(json!([]));
    };
    let orders = super::rows(
        c,
        "SELECT o.record_id, o.symbol, CAST(json_extract(o.order_id,'$') AS TEXT) order_id,
  o.direction, o.filled_volume volume, o.avg_price price,
  o.conversion_price_currency price_currency, o.conversion_value_currency value_currency,
  o.conversion_rate rate, e.created_at_us, e.execution_kind
  FROM executerecord e JOIN execution_order o ON o.record_id=e.id
  WHERE e.account_id=?1 AND e.result_staged=0 AND e.channel_type=?2
  AND e.created_at_us>?3 AND e.created_at_us<=?4 AND o.filled_volume>0
  AND o.order_id_state='value' AND json_type(o.order_id) IN ('text','integer')
  AND o.avg_price>0 AND o.symbol IS NOT NULL AND o.direction IN ('BUY','SELL')
  AND NOT EXISTS (SELECT 1 FROM business_trade t WHERE t.record_id=o.record_id
     AND t.symbol=o.symbol AND CAST(json_extract(t.order_id,'$') AS TEXT)=CAST(json_extract(o.order_id,'$') AS TEXT))
  ORDER BY e.created_at_us, o.ordinal",
        &[&s.account_id, &s.trade_channel, &start, &end],
    )?;
    let saved = saved(c, s.account_id, start, end)?;
    let mut by_order = std::collections::BTreeMap::new();
    for t in &saved {
        if let (Some(h), Some(id)) = (&t.history, t.order_sys_id.as_deref()) {
            let (volume, ids) = by_order
                .entry((h.record_id, t.symbol.as_str(), id))
                .or_insert((0.0, Vec::new()));
            *volume += t.volume;
            ids.push(&h.trade_id);
        }
    }
    let mut gaps = Vec::new();
    for mut order in orders {
        let key = (
            order["record_id"].as_i64().unwrap(),
            order["symbol"].as_str().unwrap(),
            order["order_id"].as_str().unwrap(),
        );
        let (volume, ids) = by_order.get(&key).cloned().unwrap_or_default();
        if volume < order["volume"].as_f64().unwrap() * (1.0 - 1e-10) {
            order["known"] = json!(ids);
            gaps.push(order);
        }
    }
    Ok(Value::Array(gaps))
}

const KNOWN: &str = "SELECT 1 FROM business_trade t JOIN executerecord r ON r.id=t.record_id
 WHERE r.account_id=?1 AND r.result_staged=0 AND t.symbol=?2
 AND ctp_trade_key(json_extract(t.extra,'$.exchange_id') || ':' || json_extract(t.extra,'$.trading_day')
 || ':' || t.symbol || ':' || trim(json_extract(t.trade_id,'$'))) = ?3";

pub(crate) fn saved(
    c: &Connection,
    account: i64,
    after: i64,
    until: i64,
) -> Result<Vec<Trade>, AnalysisError> {
    // Date-only trades belong to their trading day even if the last observation preceded close.
    let mut stmt = c
        .prepare(
            "SELECT payload FROM account_external_trade WHERE account_id=?1
      AND traded_at_us>?2 AND traded_at_us<=?3+86400000000
      AND CASE WHEN json_extract(payload,'$.settlement_day') IS NULL THEN traded_at_us<=?3
        ELSE json_extract(payload,'$.settlement_day')>coalesce(date(?2/1000000,'unixepoch','+8 hours'),'')
         AND json_extract(payload,'$.settlement_day')<=coalesce(date(?3/1000000,'unixepoch','+8 hours'),'9999-12-31')
      END ORDER BY traded_at_us,trade_key",
        )
        .map_err(sql)?;
    let mut cursor = stmt.query(params![account, after, until]).map_err(sql)?;
    let mut trades = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    while let Some(row) = cursor.next().map_err(sql)? {
        let trade: Trade = serde_json::from_str(&row.get::<_, String>(0).map_err(sql)?)
            .map_err(|e| failure("ANALYSIS_FACTS", e.to_string()))?;
        if seen.insert(trade_key(&trade.key)) && !known(c, account, &trade)? {
            trades.push(trade);
        }
    }
    Ok(trades)
}

pub(super) fn effective(
    c: &Connection,
    state: &State,
    after: i64,
    until: i64,
) -> Result<Vec<Trade>, AnalysisError> {
    let mut trades = saved(c, state.account_id, after, until)?;
    if trades.iter().any(|t| t.settlement_day.is_some()) {
        crate::ctp_fees::exclude_baseline_fills(c, state, &mut trades).map_err(sql)?;
    }
    Ok(trades)
}

fn known(c: &Connection, account: i64, t: &Trade) -> Result<bool, AnalysisError> {
    if let Some(h) = &t.history {
        return c
            .prepare_cached(
                "SELECT 1 FROM business_trade t JOIN executerecord r ON r.id=t.record_id
           WHERE r.account_id=?1 AND r.result_staged=0 AND t.symbol=?2
           AND CAST(json_extract(t.trade_id,'$') AS TEXT)=?3",
            )
            .map_err(sql)?
            .exists(params![account, t.symbol, h.trade_id])
            .map_err(sql);
    }
    c.prepare_cached(KNOWN)
        .map_err(sql)?
        .exists(params![account, t.symbol, trade_key(&t.key)])
        .map_err(sql)
}

fn recorded(c: &Connection, account: i64, t: &Trade) -> Result<bool, AnalysisError> {
    Ok(known(c,account,t)? || c.prepare_cached("SELECT 1 FROM account_external_trade WHERE account_id=?1 AND ctp_trade_key(trade_key)=?2")
        .map_err(sql)?.exists(params![account,trade_key(&t.key)]).map_err(sql)?)
}

pub(super) fn candidates(c: &Connection, state: &State, q: &Value) -> Result<Value, AnalysisError> {
    let mut missing = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for t in parse(state, q)? {
        if seen.insert(trade_key(&t.key)) && !recorded(c, state.account_id, &t)? {
            missing.push(t);
        }
    }
    Ok(json!({"trades":missing}))
}

fn parse(state: &State, q: &Value) -> Result<Vec<Trade>, AnalysisError> {
    let trades: Vec<Trade> = serde_json::from_value(q["trades"].clone())
        .map_err(|e| failure("INVALID_REQUEST", e.to_string()))?;
    let history = q["automatic"] == true;
    if !trades.is_empty() && history == (state.trade_channel == "ctp") {
        return Err(failure("INVALID_REQUEST", "当前渠道不支持该成交来源"));
    }
    if trades.iter().any(|t| t.history.is_some() != history) {
        return Err(failure("INVALID_REQUEST", "补录成交来源不匹配"));
    }
    Ok(trades)
}

fn validate_history(
    c: &Connection,
    state: &State,
    t: &Trade,
    h: &HistoryFill,
    time: i64,
) -> Result<(), AnalysisError> {
    let in_window = matches!((state.baseline_time,state.last_time),(Some(start),Some(end)) if start<time && time<=end);
    let positive = t.volume > 0.0 && t.price > 0.0 && t.multiplier > 0.0 && h.rate > 0.0;
    let order = c.prepare_cached("SELECT 1 FROM execution_order o JOIN executerecord e ON o.record_id=e.id
        WHERE e.account_id=?1 AND e.result_staged=0 AND o.record_id=?2 AND o.symbol=?3
        AND CAST(json_extract(o.order_id,'$') AS TEXT)=?4 AND o.direction=?5 AND o.filled_volume>0
        AND o.conversion_rate=?6 AND o.conversion_price_currency=?7 AND o.conversion_value_currency=?8")
        .map_err(sql)?.exists(params![state.account_id,h.record_id,t.symbol,t.order_sys_id,t.direction,h.rate,h.price_currency,h.value_currency]).map_err(sql)?;
    if !in_window || !positive || h.trade_id.is_empty() || !order {
        return Err(failure("INVALID_REQUEST", "成交与历史委托不符"));
    }
    Ok(())
}

pub(super) fn save(c: &Connection, state: &State, q: &Value) -> Result<(), AnalysisError> {
    let account = state.account_id;
    for t in parse(state, q)? {
        let time = time_us::parse(&t.time).map_err(|e| failure("INVALID_REQUEST", e))?;
        if let Some(h) = &t.history {
            validate_history(c, state, &t, h, time)?;
        }
        let inserted = !recorded(c, account, &t)?
            && c.execute(
                "INSERT INTO account_external_trade(account_id,trade_key,traded_at_us,payload)
             VALUES(?1,?2,?3,?4) ON CONFLICT DO NOTHING",
                params![account, t.key, time, json!(t).to_string()],
            )
            .map_err(sql)?
                == 1;
        if !inserted {
            return Err(failure("INVALID_REQUEST", "成交已记录，请重新查询"));
        }
    }
    for key in q["remove_trades"].as_array().into_iter().flatten() {
        if c.execute(
            "DELETE FROM account_external_trade WHERE account_id=?1 AND trade_key=?2",
            params![account, key.as_str()],
        )
        .map_err(sql)?
            == 0
        {
            return Err(failure("INVALID_REQUEST", "补录成交不存在"));
        }
    }
    Ok(())
}
