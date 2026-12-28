//! 历史补录与柜台成交共用账户存储。补录不得改变原执行审计。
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

// 展示缺口与写入前复核使用相同证据，写事务只读取对应的执行。
fn history_orders(
    c: &Connection,
    s: &State,
    record: Option<i64>,
) -> Result<Vec<Value>, AnalysisError> {
    super::rows(
        c,
        include_str!("history_orders.sql"),
        &[
            &s.account_id,
            &s.broker_type,
            &s.baseline_time,
            &s.last_time,
            &record.unwrap_or(i64::MIN),
            &record.unwrap_or(i64::MAX),
        ],
    )
}

pub(super) fn order_gaps(c: &Connection, s: &State) -> Result<Value, AnalysisError> {
    let (Some(start), Some(end)) = (s.baseline_time, s.last_time) else {
        return Ok(json!([]));
    };
    let orders = history_orders(c, s, None)?;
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

const KNOWN: &str = "SELECT 1 FROM account_trade t
 WHERE t.account_id=?1 AND t.symbol=?2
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
            "SELECT supplement FROM account_trade WHERE supplement IS NOT NULL AND account_id=?1
      AND trade_time_us>?2 AND trade_time_us<=?3+86400000000
      AND CASE WHEN json_extract(supplement,'$.settlement_day') IS NULL THEN trade_time_us<=?3
        ELSE json_extract(supplement,'$.settlement_day')>coalesce(date(?2/1000000,'unixepoch','+8 hours'),'')
         AND json_extract(supplement,'$.settlement_day')<=coalesce(date(?3/1000000,'unixepoch','+8 hours'),'9999-12-31')
      END ORDER BY trade_time_us,trade_key",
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
                "SELECT 1 FROM account_trade t
           WHERE t.account_id=?1 AND t.symbol=?2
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
    Ok(known(c,account,t)? || c.prepare_cached("SELECT 1 FROM account_trade WHERE account_id=?1 AND ctp_trade_key(json_extract(supplement,'$.key'))=?2")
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
    if !trades.is_empty() && history == (state.broker_type == "ctp") {
        return Err(failure("INVALID_REQUEST", "当前交易接口不支持该成交来源"));
    }
    if trades.iter().any(|t| t.history.is_some() != history) {
        return Err(failure("INVALID_REQUEST", "补录成交来源不匹配"));
    }
    Ok(trades)
}

fn validate_history(
    orders: &[Value],
    state: &State,
    t: &Trade,
    h: &HistoryFill,
    time: i64,
) -> Result<(), AnalysisError> {
    let in_window = matches!((state.baseline_time,state.last_time),(Some(start),Some(end)) if start<time && time<=end);
    let positive = t.volume > 0.0 && t.price > 0.0 && t.multiplier > 0.0 && h.rate > 0.0;
    let order = orders.iter().any(|o| {
        o["symbol"] == t.symbol
            && o["order_id"].as_str() == t.order_sys_id.as_deref()
            && o["direction"] == t.direction
            && o["rate"].as_f64() == Some(h.rate)
            && o["price_currency"] == h.price_currency
            && o["value_currency"] == h.value_currency
            && o["volume"].as_f64().is_some_and(|q| t.volume <= q)
    });
    if !in_window || !positive || h.trade_id.is_empty() || !order {
        return Err(failure("INVALID_REQUEST", "成交与历史委托不符"));
    }
    Ok(())
}

pub(super) fn save(c: &Connection, state: &State, q: &Value) -> Result<(), AnalysisError> {
    let account = state.account_id;
    // 补录不改变原委托证据，成交是否重复仍须逐笔查询。
    let mut current_record = None;
    let mut orders = Vec::new();
    for t in parse(state, q)? {
        let time = time_us::parse(&t.time).map_err(|e| failure("INVALID_REQUEST", e))?;
        if let Some(h) = &t.history {
            if current_record != Some(h.record_id) {
                orders = history_orders(c, state, Some(h.record_id))?;
                current_record = Some(h.record_id);
            }
            validate_history(&orders, state, &t, h, time)?;
        }
        let inserted = !recorded(c, account, &t)?
            && c.execute(
                "INSERT INTO account_trade(account_id,trade_key,trade_time_us,supplement,execution_id)
             VALUES(?1,'supplement:'||?2,?3,?4,(SELECT execution_id FROM executerecord WHERE account_id=?1 AND id=json_extract(?4,'$.history.record_id'))) ON CONFLICT DO NOTHING",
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
            "DELETE FROM account_trade WHERE account_id=?1 AND supplement IS NOT NULL AND trade_key='supplement:'||?2",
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
