//! 历史补录与柜台成交共用账户存储。补录不得改变原执行审计。
use super::{failure, settlement::trade_key, sql, State};
use crate::{error::AnalysisError, time_us};
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Serialize, Deserialize)]
pub(crate) struct Trade {
    pub key: String,
    pub time: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settlement_day: Option<String>,
    // 只描述当前分析区间的归属，不能写回原补录。
    #[serde(skip)]
    pub baseline_uncertain: bool,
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

type OrderKey = (i64, String, String);

#[derive(Clone, Copy, Serialize, PartialEq)]
struct Fill {
    volume: f64,
    price: f64,
}

#[derive(Default)]
struct Coverage {
    fills: BTreeMap<String, Fill>,
    conflict: bool,
}

impl Coverage {
    fn add(&mut self, id: &str, volume: f64, price: f64) {
        let fill = Fill { volume, price };
        self.conflict |= id.trim().is_empty()
            || volume <= 0.
            || price <= 0.
            || self
                .fills
                .insert(id.to_owned(), fill)
                .is_some_and(|prev| prev != fill);
    }

    fn complete(&self, order: &Value) -> bool {
        let mut volume = 0.;
        let mut total = 0.;
        for fill in self.fills.values() {
            volume += fill.volume;
            total += fill.volume * fill.price;
        }
        let price = order["price"].as_f64().unwrap();
        !self.conflict
            && volume > 0.
            && volume.is_finite()
            && (volume - order["volume"].as_f64().unwrap()).abs() <= volume * 1e-10
            && (total / volume - price).abs() <= (price * 1e-9).max(1e-8)
    }
}

// 原生成交优先。展示缺口和写事务各读取一次有效补录，按同一成交身份核对整单。
fn history_orders(
    c: &Connection,
    s: &State,
    record_ids: Option<String>,
    symbol: Option<&str>,
    order_keys: Option<String>,
) -> Result<Vec<(OrderKey, Value, Coverage)>, AnalysisError> {
    let (Some(start), Some(end)) = (s.baseline_time, s.last_time) else {
        return Ok(Vec::new());
    };
    let orders = super::rows(
        c,
        include_str!("history_orders.sql"),
        &[
            &s.account_id,
            &s.broker_type,
            &start,
            &end,
            &record_ids,
            &symbol,
            &order_keys,
        ],
    )?;
    if orders.is_empty() {
        return Ok(Vec::new());
    }
    let mut saved_by_order = BTreeMap::<_, Coverage>::new();
    for t in saved(c, s.account_id, start, end)? {
        if let (Some(h), Some(id)) = (t.history, t.order_sys_id) {
            saved_by_order
                .entry((h.record_id, t.symbol, id))
                .or_default()
                .add(&h.trade_id, t.volume, t.price);
        }
    }
    let mut gaps = Vec::new();
    for mut order in orders {
        let key = (
            order["record_id"].as_i64().unwrap(),
            order["symbol"].as_str().unwrap().to_owned(),
            order["order_id"].as_str().unwrap().to_owned(),
        );
        let mut coverage = saved_by_order.remove(&key).unwrap_or_default();
        let fields = order.as_object_mut().unwrap();
        coverage.conflict |= fields.remove("owners") != Some(json!(1));
        let raw = fields.remove("native").unwrap();
        let native: Vec<Value> = serde_json::from_str(raw.as_str().unwrap())
            .map_err(|e| failure("ANALYSIS_FACTS", e.to_string()))?;
        for fill in native {
            coverage.add(
                fill["id"].as_str().unwrap_or_default(),
                fill["volume"].as_f64().unwrap_or_default(),
                fill["price"].as_f64().unwrap_or_default(),
            );
        }
        if !coverage.complete(&order) {
            gaps.push((key, order, coverage));
        }
    }
    Ok(gaps)
}

pub(super) fn order_gaps(c: &Connection, s: &State, q: &Value) -> Result<Value, AnalysisError> {
    let ids = &q["record_ids"];
    if ids.as_array().is_some_and(Vec::is_empty) {
        return Ok(json!([]));
    }
    let record_ids = (!ids.is_null()).then(|| ids.to_string());
    Ok(Value::Array(
        history_orders(c, s, record_ids, q["symbol"].as_str(), None)?
            .into_iter()
            .map(|(_, mut order, coverage)| {
                order["known"] = json!(coverage.fills.keys().collect::<Vec<_>>());
                order["known_fills"] = json!(coverage.fills);
                order["conflict"] = json!(coverage.conflict);
                order
            })
            .collect(),
    ))
}

// 原生身份与物理 trade_key 不同，旧审计行也按成交字段核对。
fn native_id_sql(history: bool) -> &'static str {
    if history {
        "CAST(json_extract(t.trade_id,'$') AS TEXT)"
    } else {
        "ctp_trade_key(json_extract(t.extra,'$.exchange_id') || ':' || json_extract(t.extra,'$.trading_day')
          || ':' || t.symbol || ':' || trim(json_extract(t.trade_id,'$')))"
    }
}

fn candidate_id(t: &Trade) -> String {
    t.history
        .as_ref()
        .map_or_else(|| trade_key(&t.key), |h| h.trade_id.clone())
}

pub(crate) fn saved(
    c: &Connection,
    account: i64,
    after: i64,
    until: i64,
) -> Result<Vec<Trade>, AnalysisError> {
    load(c, account, after, until, false)
}

fn load(
    c: &Connection,
    account: i64,
    after: i64,
    until: i64,
    include_opening_day: bool,
) -> Result<Vec<Trade>, AnalysisError> {
    // 结算单只有交易日。周五夜盘已进入周一，不能按 24 小时限制查询。
    let boundary = |time| {
        crate::calendar::performance_day(time, true)
            .ok()
            .map(|d| d.to_string())
    };
    let mut stmt = c
        .prepare(
            "SELECT supplement FROM account_trade WHERE supplement IS NOT NULL AND account_id=?1
      AND CASE WHEN json_extract(supplement,'$.settlement_day') IS NULL
        THEN trade_time_us>?2 AND trade_time_us<=?3
        ELSE (json_extract(supplement,'$.settlement_day')>coalesce(?4,'')
              OR (?6 AND json_extract(supplement,'$.settlement_day')=?4))
         AND json_extract(supplement,'$.settlement_day')<=coalesce(?5,'9999-12-31')
      END ORDER BY trade_time_us,trade_key",
        )
        .map_err(sql)?;
    let mut cursor = stmt
        .query(params![
            account,
            after,
            until,
            boundary(after),
            boundary(until),
            include_opening_day
        ])
        .map_err(sql)?;
    let mut trades = Vec::new();
    let mut seen = BTreeSet::new();
    while let Some(row) = cursor.next().map_err(sql)? {
        let trade: Trade = serde_json::from_str(&row.get::<_, String>(0).map_err(sql)?)
            .map_err(|e| failure("ANALYSIS_FACTS", e.to_string()))?;
        if seen.insert(trade_key(&trade.key)) {
            trades.push(trade);
        }
    }
    let known = native_matches(c, account, &trades)?;
    Ok(trades
        .into_iter()
        .zip(known)
        .filter_map(|(trade, found)| (!found).then_some(trade))
        .collect())
}

// 只保留本批待查身份。原生成交可能在补录窗口之外，按账户和品种读取。
fn native_matches(
    c: &Connection,
    account: i64,
    trades: &[Trade],
) -> Result<Vec<bool>, AnalysisError> {
    if let [t] = trades {
        return Ok(vec![known(c, account, t)?]);
    }
    let mut found = vec![false; trades.len()];
    for history in [true, false] {
        let identity = |t: &Trade| (t.symbol.clone(), candidate_id(t));
        let mut pending = BTreeSet::new();
        let mut symbols = BTreeSet::new();
        for t in trades.iter().filter(|t| t.history.is_some() == history) {
            pending.insert(identity(t));
            symbols.insert(&t.symbol);
        }
        if pending.is_empty() {
            continue;
        }
        let symbols = serde_json::to_string(&symbols).unwrap();
        let mut stmt = c
            .prepare_cached(&format!(
                "SELECT t.symbol, {} FROM account_trade t
                 WHERE t.account_id=?1 AND t.symbol IN (SELECT value FROM json_each(?2))",
                native_id_sql(history)
            ))
            .map_err(sql)?;
        let mut rows = stmt.query(params![account, symbols]).map_err(sql)?;
        while let Some(row) = rows.next().map_err(sql)? {
            if let Some(id) = row.get::<_, Option<String>>(1).map_err(sql)? {
                pending.remove(&(row.get(0).map_err(sql)?, id));
                if pending.is_empty() {
                    break;
                }
            }
        }
        for (t, matched) in trades.iter().zip(&mut found) {
            if t.history.is_some() == history {
                *matched = !pending.contains(&identity(t));
            }
        }
    }
    Ok(found)
}

pub(super) fn effective(
    c: &Connection,
    state: &State,
    after: i64,
    until: i64,
) -> Result<Vec<Trade>, AnalysisError> {
    // 仅首个非空区间可接收基准当天的日期型成交。后续同日增量不能再计一次。
    let opening = state.baseline_time == Some(after) && until > after;
    let mut trades = load(c, state.account_id, after, until, opening)?;
    if trades.iter().any(|t| t.settlement_day.is_some()) {
        crate::ctp_fees::exclude_baseline_fills(c, state, &mut trades).map_err(sql)?;
    }
    Ok(trades)
}

fn known(c: &Connection, account: i64, t: &Trade) -> Result<bool, AnalysisError> {
    c.prepare_cached(&format!(
        "SELECT 1 FROM account_trade t WHERE t.account_id=?1 AND t.symbol=?2 AND {}=?3",
        native_id_sql(t.history.is_some())
    ))
    .map_err(sql)?
    .exists(params![account, t.symbol, candidate_id(t)])
    .map_err(sql)
}

// 预览和保存分别在各自事务内核对。只保留本次请求中尚未补录的规范化键。
fn checked_trades(
    c: &Connection,
    account: i64,
    trades: Vec<Trade>,
) -> Result<impl Iterator<Item = (Trade, bool)>, AnalysisError> {
    let native = native_matches(c, account, &trades)?;
    let mut pending = BTreeSet::new();
    for (t, matched) in trades.iter().zip(&native) {
        if !matched {
            pending.insert(trade_key(&t.key));
        }
    }
    if !pending.is_empty() {
        let mut statement = c
            .prepare_cached(
                "SELECT ctp_trade_key(json_extract(supplement,'$.key')) FROM account_trade
             WHERE account_id=?1 AND supplement IS NOT NULL",
            )
            .map_err(sql)?;
        let mut rows = statement.query([account]).map_err(sql)?;
        while let Some(row) = rows.next().map_err(sql)? {
            if let Some(key) = row.get::<_, Option<String>>(0).map_err(sql)? {
                pending.remove(&key);
                if pending.is_empty() {
                    break;
                }
            }
        }
    }
    // 首次出现即消费该键。预览忽略后续重复，保存按输入顺序遇到冲突就回滚。
    Ok(trades.into_iter().zip(native).map(move |(trade, matched)| {
        let first = pending.remove(&trade_key(&trade.key));
        (trade, first && !matched)
    }))
}

pub(super) fn candidates(c: &Connection, state: &State, q: &Value) -> Result<Value, AnalysisError> {
    let missing: Vec<_> = checked_trades(c, state.account_id, parse(state, q)?)?
        .filter_map(|(trade, available)| available.then_some(trade))
        .collect();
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

fn validate_history(c: &Connection, state: &State, trades: &[Trade]) -> Result<(), AnalysisError> {
    let mut pending = BTreeMap::<_, Vec<_>>::new();
    for t in trades {
        let Some(h) = &t.history else { continue };
        let time = time_us::parse(&t.time).map_err(|e| failure("INVALID_REQUEST", e))?;
        let in_window = matches!((state.baseline_time,state.last_time),(Some(start),Some(end)) if start<time && time<=end);
        if !in_window || t.multiplier <= 0. || h.rate <= 0. {
            return Err(failure("INVALID_REQUEST", "成交与历史委托不符"));
        }
        pending
            .entry((
                h.record_id,
                t.symbol.clone(),
                t.order_sys_id.clone().unwrap_or_default(),
            ))
            .or_default()
            .push((t, h));
    }
    if pending.is_empty() {
        return Ok(());
    }
    let keys = serde_json::to_string(&pending.keys().collect::<Vec<_>>()).unwrap();
    for (key, order, mut coverage) in history_orders(c, state, None, None, Some(keys))? {
        let Some(rows) = pending.remove(&key) else {
            continue;
        };
        for (t, h) in rows {
            if order["direction"] != t.direction
                || order["rate"].as_f64() != Some(h.rate)
                || order["price_currency"] != h.price_currency
                || order["value_currency"] != h.value_currency
                || coverage.fills.contains_key(&h.trade_id)
            {
                return Err(failure("INVALID_REQUEST", "成交与历史委托不符"));
            }
            coverage.add(&h.trade_id, t.volume, t.price);
        }
        if !coverage.complete(&order) {
            return Err(failure(
                "INVALID_REQUEST",
                "历史成交数量或均价未核平，请重新查询",
            ));
        }
    }
    if !pending.is_empty() {
        return Err(failure("INVALID_REQUEST", "历史委托缺口已变化，请重新查询"));
    }
    Ok(())
}

pub(super) fn save(c: &Connection, state: &State, q: &Value) -> Result<(), AnalysisError> {
    let account = state.account_id;
    let trades = parse(state, q)?;
    validate_history(c, state, &trades)?;
    for (t, available) in checked_trades(c, account, trades)? {
        let time = time_us::parse(&t.time).map_err(|e| failure("INVALID_REQUEST", e))?;
        let inserted = available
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
