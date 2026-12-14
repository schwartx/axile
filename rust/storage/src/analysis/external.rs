//! Account-level CTP fills are never attributed to an algorithm execution.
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
}

const KNOWN: &str = "SELECT 1 FROM business_trade t JOIN executerecord r ON r.id=t.record_id
 WHERE r.account_id=?1 AND r.result_staged=0 AND t.symbol=?2
 AND ctp_trade_key(json_extract(t.extra,'$.exchange_id') || ':' || json_extract(t.extra,'$.trading_day')
 || ':' || t.symbol || ':' || trim(json_extract(t.trade_id,'$'))) = ?3";

pub(super) fn saved(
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
    if state.trade_channel != "ctp" {
        return Err(failure("INVALID_REQUEST", "仅 CTP 支持补录柜台成交"));
    }
    serde_json::from_value(q["trades"].clone())
        .map_err(|e| failure("INVALID_REQUEST", e.to_string()))
}

pub(super) fn save(c: &Connection, state: &State, q: &Value) -> Result<(), AnalysisError> {
    let account = state.account_id;
    for t in parse(state, q)? {
        let time = time_us::parse(&t.time).map_err(|e| failure("INVALID_REQUEST", e))?;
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
