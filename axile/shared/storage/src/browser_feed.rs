//! Read-only, forward-only desktop notifications from already committed facts.
use crate::error::AnalysisError;
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use std::collections::{hash_map::Entry, HashMap};
use std::path::Path;

fn invalid(error: impl ToString) -> AnalysisError {
    AnalysisError::new("BROWSER_FEED", error.to_string())
}

const ORDER: &str = "
SELECT e.id, e.account_id, coalesce(e.ts_exchange_us,e.ts_local_created_us),
 json_object('key',e.event_uid,'execution',e.execution_id,'account',a.name,'symbol',e.symbol,
 'status',coalesce(json_extract(e.details,'$.order.status'),case e.event_type when 'ORDER_SUBMITTED' then '已提交' when 'ORDER_ACKNOWLEDGED' then '已确认' else '已终结' end),
 'direction',json_extract(e.details,'$.order.direction'),'price',json_extract(e.details,'$.order.price'),
 'volume',json_extract(e.details,'$.order.volume'),'filled',json_extract(e.details,'$.order.filled_volume'))
FROM execution_event e JOIN account a ON a.id=e.account_id
WHERE e.id>?1 AND e.id<=?2 AND e.account_id IN (SELECT value FROM json_each(?3))
AND e.event_type IN ('ORDER_SUBMITTED','ORDER_ACKNOWLEDGED','ORDER_TERMINAL') ORDER BY e.id LIMIT 128";

const TRADE: &str = "
SELECT t.rowid,t.account_id,t.trade_time_us,
 json_object('key',json_array(t.account_id,coalesce(t.symbol,s.map_key),t.order_id,t.trade_id,t.trade_time_us),
 'execution',t.execution_id,'account',a.name,'symbol',coalesce(t.symbol,s.map_key),
 'direction',coalesce(json_extract(t.extra,'$.direction'),(SELECT direction FROM execution_order o
 WHERE o.record_id=e.id AND o.order_id=t.order_id AND o.path=coalesce(s.path,'')||'/orders' LIMIT 1)),
 'volume',t.trade_volume,'price',t.trade_price,'price_currency',t.price_currency,'value_currency',t.value_currency,
 'value',coalesce(t.trade_volume*t.trade_price*coalesce(z.unit_multiplier,json_extract(t.extra,'$.multiplier')),json_extract(t.extra,'$.raw_trade_data.amount')) *
    CASE WHEN t.rate IS NULL AND t.price_currency IS NULL AND t.value_currency IS NULL THEN 1
         WHEN t.rate>0 THEN t.rate END)
FROM account_trade t JOIN account a ON a.id=t.account_id
LEFT JOIN executerecord e ON t.account_id=e.account_id AND t.execution_id=e.execution_id
LEFT JOIN execution_symbol_result s ON s.record_id=e.id AND s.map_key=t.symbol
LEFT JOIN execution_symbol_sizing z ON z.record_id=s.record_id AND z.path=s.path||'/sizing'
WHERE t.rowid>?1 AND t.rowid<=?2 AND t.account_id IN (SELECT value FROM json_each(?3))
AND t.supplement IS NULL AND t.trade_time_us IS NOT NULL ORDER BY t.rowid LIMIT 128";

const EXECUTION: &str = "
SELECT n.sequence,n.account_id,n.created_at_us,
 json_object('key',n.id,'execution',json_extract(n.context,'$.execution.id'),'account',a.name,
 'status',json_extract(n.context,'$.execution.status'),'equity',json_extract(n.context,'$.assets.total_assets'),
 'currency',json_extract(n.context,'$.assets.currency'),'trades',json_extract(n.context,'$.trades'),
 'orders',json_extract(n.context,'$.orders'),'symbols',json_extract(n.context,'$.symbols'))
FROM notification_event n JOIN account a ON a.id=n.account_id WHERE n.sequence>?1 AND n.sequence<=?2
AND n.account_id IN (SELECT value FROM json_each(?3)) AND n.event_type='execution.finished' ORDER BY n.sequence LIMIT 128";

fn read(db: &Connection, req: &Value) -> Result<Value, AnalysisError> {
    let mut output = json!({});
    for (kind, head_sql, select) in [
        (
            "order",
            "SELECT coalesce(max(id),0) FROM execution_event",
            ORDER,
        ),
        (
            "trade",
            "SELECT coalesce(max(rowid),0) FROM account_trade",
            TRADE,
        ),
        (
            "execution",
            "SELECT coalesce(max(sequence),0) FROM notification_event",
            EXECUTION,
        ),
    ] {
        let Some(query) = req.get(kind) else { continue };
        let head: i64 = db.query_row(head_sql, [], |r| r.get(0)).map_err(invalid)?;
        let mut events = Vec::new();
        let mut cursor = head;
        if let Some(after) = query["after"].as_i64().filter(|after| *after < head) {
            let mut statement = db.prepare(select).map_err(invalid)?;
            let mut rows = statement
                .query(params![after, head, query["accounts"].to_string()])
                .map_err(invalid)?;
            let mut daily_returns = HashMap::new();
            while let Some(row) = rows.next().map_err(invalid)? {
                let seq: i64 = row.get(0).map_err(invalid)?;
                let account: i64 = row.get(1).map_err(invalid)?;
                let time: i64 = row.get(2).map_err(invalid)?;
                let raw: String = row.get(3).map_err(invalid)?;
                let mut event: Value = serde_json::from_str(&raw).map_err(invalid)?;
                if kind == "execution" {
                    let change = match daily_returns.entry(account) {
                        Entry::Occupied(entry) => entry.into_mut(),
                        Entry::Vacant(entry) => entry.insert(
                            crate::analysis::returns_on(db, account, false)?["live_daily_return"]
                                .take(),
                        ),
                    };
                    event["change"] = change.clone();
                    let orders = event
                        .as_object_mut()
                        .unwrap()
                        .remove("orders")
                        .unwrap_or_default();
                    let symbols = event
                        .as_object_mut()
                        .unwrap()
                        .remove("symbols")
                        .unwrap_or_default();
                    if let Some(trades) = event["trades"].as_array_mut() {
                        for trade in trades {
                            let order = orders.as_array().and_then(|items| {
                                items.iter().find(|o| {
                                    o["order_id"] == trade["order_id"]
                                        && o["symbol"] == trade["symbol"]
                                })
                            });
                            let multiplier = symbols
                                .as_array()
                                .and_then(|items| {
                                    items.iter().find(|s| s["symbol"] == trade["symbol"])
                                })
                                .and_then(|s| s["sizing"]["unit_multiplier"].as_f64());
                            let conversion = &trade["value_conversion"];
                            let rate = if conversion.is_null() {
                                Some(1.0)
                            } else {
                                crate::fact_prices::positive(conversion["rate"].as_f64())
                            };
                            let value = trade["trade_price"]
                                .as_f64()
                                .zip(trade["trade_volume"].as_f64())
                                .zip(multiplier)
                                .zip(rate)
                                .map(|(((p, q), m), rate)| p * q * m * rate);
                            *trade = json!({
                                "symbol":trade["symbol"],"price":trade["trade_price"],"volume":trade["trade_volume"],
                                "value":value,"direction":order.map(|o|&o["direction"]),
                                "price_currency":conversion["price_currency"],"value_currency":conversion["value_currency"]
                            });
                        }
                    }
                }
                event["seq"] = json!(seq);
                event["id"] = json!(account);
                event["time"] = json!(time);
                event["kind"] = json!(kind);
                events.push(event);
                if events.len() == 128 {
                    cursor = seq;
                }
            }
        }
        output[kind] = json!({"cursor":cursor,"events":events});
    }
    Ok(output)
}

pub fn batch(path: &str, request: &Value) -> Result<Value, AnalysisError> {
    crate::with_read_snapshot(Path::new(path), |db| read(db, request))
}
