//! 账户成交按柜台身份写入，可独立于执行记录存在。
use super::facts_error;
use crate::error::AnalysisError;
use rusqlite::Connection;
use serde_json::{json, Value};
// 已发布的 0034–0050 也由同一套审计解码器读写。
pub(crate) fn table(c: &Connection) -> rusqlite::Result<&'static str> {
    c.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='account_trade')",
        [],
        |r| {
            Ok(if r.get::<_, bool>(0)? {
                "account_trade"
            } else {
                "business_trade"
            })
        },
    )
}

pub(crate) fn key(symbol: &str, id: &Value, extra: &Value) -> Option<String> {
    let text = match id {
        Value::String(v) => v.trim().to_string(),
        Value::Number(v) => v.to_string(),
        _ => return None,
    };
    if symbol.is_empty() || text.is_empty() {
        return None;
    }
    if let (Some(exchange), Some(day)) =
        (extra["exchange_id"].as_str(), extra["trading_day"].as_str())
    {
        if !exchange.is_empty() && !day.is_empty() {
            return Some(crate::analysis::settlement::trade_key(&format!(
                "{exchange}:{day}:{symbol}:{text}"
            )));
        }
    }
    Some(format!("{symbol}:{text}"))
}

/// 实时回报、首次校准与主动补查共用同一账户成交身份。
pub fn save_account_trades(path: &str, request: &Value) -> Result<Value, AnalysisError> {
    use rusqlite::params;
    let account = request["account_id"]
        .as_i64()
        .ok_or_else(|| facts_error("缺少账户编号"))?;
    let trades = request["trades"]
        .as_array()
        .ok_or_else(|| facts_error("缺少成交明细"))?;
    let c = crate::writer_scope::open_writer(std::path::Path::new(path))?;
    crate::writer_scope::immediate(&c, || {
        // 只在本次写事务内采用唯一的历史归属。没有委托证据也要保存成交。
        let missing: Vec<_> = trades
            .iter()
            .filter(|item| item[1].is_null())
            .filter_map(|item| {
                let t = &item[0];
                let order = t["order_id"].as_str().filter(|id| !id.is_empty())?;
                Some((t["symbol"].as_str()?.to_owned(), order.to_owned()))
            })
            .collect();
        let links: std::collections::HashMap<_, _> =
            crate::execution_reads::execution_links(&c, account, &missing, true)?
                .into_iter()
                .filter_map(|(s, o, e)| Some(((s, o), e?)))
                .collect();
        let mut count = 0;
        let mut statement=c.prepare_cached("INSERT INTO account_trade(account_id,trade_key,execution_id,symbol,trade_time_us,trade_id,order_id,trade_volume,trade_price,trade_value,extra,fee,fee_currency,price_currency,value_currency,rate,reference)
            VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17)
            ON CONFLICT(account_id,trade_key) DO UPDATE SET
                execution_id=coalesce(account_trade.execution_id,excluded.execution_id),
                fee=coalesce(account_trade.fee,excluded.fee),
                fee_currency=coalesce(account_trade.fee_currency,excluded.fee_currency),
                price_currency=coalesce(account_trade.price_currency,excluded.price_currency),
                value_currency=coalesce(account_trade.value_currency,excluded.value_currency),
                rate=coalesce(account_trade.rate,excluded.rate),
                reference=coalesce(account_trade.reference,excluded.reference),
                extra=CASE WHEN account_trade.fee IS NULL AND excluded.fee IS NOT NULL
                    THEN json_set(coalesce(account_trade.extra,'{}'),'$.commission',excluded.fee,'$.commission_asset',excluded.fee_currency)
                    ELSE account_trade.extra END
            WHERE ((account_trade.execution_id IS NULL AND excluded.execution_id IS NOT NULL )
                   OR (account_trade.rate IS NULL AND excluded.rate IS NOT NULL)
                   OR (account_trade.fee IS NULL AND excluded.fee IS NOT NULL))
              AND account_trade.trade_price=excluded.trade_price AND account_trade.trade_volume=excluded.trade_volume
              AND (account_trade.order_id IS NULL OR account_trade.order_id IN ('null','\"\"') OR account_trade.order_id=excluded.order_id)").map_err(super::sql)?;
        for item in trades {
            let t = &item[0];
            let symbol = t["symbol"].as_str().unwrap_or_default();
            let id =
                key(symbol, &t["trade_id"], t).ok_or_else(|| facts_error("柜台成交缺少身份"))?;
            let at = crate::time_us::parse(t["trade_time"].as_str().unwrap_or_default())
                .map_err(facts_error)?;
            let mut extra = t["extra"].as_object().cloned().unwrap_or_default();
            for &name in super::encode::TRADE_FACTS {
                if !t[name].is_null() {
                    extra.insert(name.into(), t[name].clone());
                }
            }
            if t["offset_flag"].as_str().is_some_and(|v| !v.is_empty()) {
                match t["direction"].as_str() {
                    Some("BUY") => extra["direction"] = json!("0"),
                    Some("SELL") => extra["direction"] = json!("1"),
                    _ => {}
                }
            } else {
                extra.remove("offset_flag");
            }
            if !item[2].is_null() {
                extra.insert("multiplier".into(), item[2].clone());
            }
            count += statement
                .execute(params![
                    account,
                    id,
                    item[1].as_str().or_else(|| links
                        .get(&(symbol.to_owned(), t["order_id"].as_str()?.to_owned()))
                        .map(String::as_str)),
                    symbol,
                    at,
                    t["trade_id"].to_string(),
                    t["order_id"].to_string(),
                    t["trade_volume"].as_f64(),
                    t["trade_price"].as_f64(),
                    t["trade_value"].as_f64(),
                    serde_json::to_string(&extra).unwrap(),
                    t["commission"].as_f64(),
                    t["commission_asset"].as_str().filter(|v| !v.is_empty()),
                    t["value_conversion"]["price_currency"].as_str(),
                    t["value_conversion"]["value_currency"].as_str(),
                    t["value_conversion"]["rate"].as_f64(),
                    t["value_conversion"].get("reference").map(Value::to_string)
                ])
                .map_err(super::sql)?;
        }
        if count > 0 {
            c.execute("INSERT INTO account_analysis(account_id,source_version,dirty_record) VALUES(?1,1,0)
            ON CONFLICT(account_id) DO UPDATE SET source_version=source_version+1,dirty_record=0,requested=1,failures=0,retry_at_us=0,error=NULL",[account]).map_err(super::sql)?;
        }
        Ok(json!(count))
    })
}
