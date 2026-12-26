//! 账户成交按柜台身份写入，可独立于执行记录存在。
use super::facts_error;
use crate::error::AnalysisError;
use axile_accounting::{assets::Conversion, resident::AccountTrade};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Sender};
use std::thread::{self, JoinHandle};
use std::time::Duration;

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
        Value::String(v) => v.as_str(),
        Value::Number(v) => &v.to_string(),
        _ => return None,
    };
    trade_key(
        symbol,
        text,
        extra["exchange_id"].as_str().unwrap_or_default(),
        extra["trading_day"].as_str().unwrap_or_default(),
    )
}

fn trade_key(symbol: &str, text: &str, exchange: &str, day: &str) -> Option<String> {
    let text = text.trim();
    if symbol.is_empty() || text.is_empty() {
        return None;
    }
    if !exchange.is_empty() && !day.is_empty() {
        return Some(crate::analysis::settlement::trade_key(&format!(
            "{exchange}:{day}:{symbol}:{text}"
        )));
    }
    Some(format!("{symbol}:{text}"))
}

pub(crate) fn ctp_direction(code: Option<&str>, has_offset: bool) -> Option<&'static str> {
    match (has_offset, code?) {
        (true, "0") => Some("BUY"),
        (true, "1") => Some("SELL"),
        _ => None,
    }
}

pub fn conversion_reference(value: &Conversion) -> Value {
    let index = |v: &axile_accounting::assets::Index| {
        json!({
            "symbol":v.0,"index":v.1,"ask_rate":v.2,"time_ms":v.3,
            "received_at":v.4,"source":v.5,"valuation_type":v.6,"assumed_at":v.7
        })
    };
    value.3.as_ref().map_or_else(
        || json!({}),
        |(quote, base, generation)| {
            json!({
                "quote_index":index(quote),"base_index":index(base),"generation":generation
            })
        },
    )
}

pub type TradeSender = Sender<(Vec<AccountTrade>, Option<Sender<()>>)>;
pub type TradeWriter = (
    std::sync::Arc<TradeSender>,
    JoinHandle<Result<(), AnalysisError>>,
);

pub fn start_trade_writer(
    path: PathBuf,
    account: i64,
    failed: fn(i64, &AnalysisError),
) -> std::io::Result<TradeWriter> {
    let (send, receive) = mpsc::channel();
    let send = std::sync::Arc::new(send);
    crate::storage_connection::register_trades(&path, account, &send)
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    let worker = thread::Builder::new()
        .name("account-trades".into())
        .spawn(move || {
            while let Ok((mut rows, mut ack)) = receive.recv() {
                for _ in 0..128 {
                    if ack.is_some() {
                        break;
                    }
                    let Ok((next, done)) = receive.try_recv() else {
                        break;
                    };
                    rows.extend(next);
                    ack = done;
                }
                let mut waiting: Vec<_> = ack.into_iter().collect();
                if !rows.is_empty() {
                    while let Err(error) = save_account_trades(&path, account, &rows) {
                        failed(account, &error);
                        match receive.recv_timeout(Duration::from_secs(1)) {
                            Ok((next, done)) => {
                                rows.extend(next);
                                if let Some(done) = done {
                                    waiting.push(done);
                                }
                            }
                            Err(mpsc::RecvTimeoutError::Timeout) => (),
                            Err(mpsc::RecvTimeoutError::Disconnected) => {
                                save_account_trades(&path, account, &rows)?;
                                break;
                            }
                        }
                    }
                }
                for done in waiting {
                    let _ = done.send(());
                }
            }
            Ok(())
        })?;
    Ok((send, worker))
}

// 重启后内存里可能没有原委托的换算依据。只恢复同一执行内唯一委托的完整证据，
// 重放时不混合两份换算，不把其他委托或未归属的成交按当前价格重新计值。
fn frozen_conversion(
    c: &Connection,
    account: i64,
    execution: &str,
    symbol: &str,
    order: &str,
    trade: &str,
) -> Result<Option<(String, String, f64, String)>, AnalysisError> {
    if order.trim().is_empty() || execution.trim().is_empty() {
        return Ok(None);
    }
    c.prepare_cached(
        "SELECT o.conversion_price_currency,o.conversion_value_currency,
                o.conversion_rate,o.conversion_reference
         FROM executerecord r JOIN execution_order o ON o.record_id=r.id
         WHERE r.account_id=?1 AND r.execution_id=?2 AND o.symbol=?3
           AND CAST(json_extract(o.order_id,'$') AS TEXT)=?4
         GROUP BY r.execution_id
         HAVING count(*)=1 AND o.conversion_kind='object'
           AND length(trim(o.conversion_price_currency))>0
           AND length(trim(o.conversion_value_currency))>0
           AND typeof(o.conversion_rate) IN ('real','integer')
           AND o.conversion_rate>0 AND o.conversion_rate<=?6
           AND CASE WHEN json_valid(o.conversion_reference) THEN json_type(o.conversion_reference)='object' END
           AND NOT EXISTS (
               SELECT 1 FROM account_trade t WHERE t.account_id=?1 AND t.trade_key=?5
                 AND (t.price_currency IS NOT NULL OR t.value_currency IS NOT NULL
                      OR t.rate IS NOT NULL OR t.reference IS NOT NULL
                      OR CAST(json_extract(t.order_id,'$') AS TEXT) IS NOT ?4))",
    )
    .and_then(|mut stmt| {
        stmt.query_row(params![account, execution, symbol, order, trade, f64::MAX], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })
        .optional()
    })
    .map_err(super::sql)
}

/// 实时回报、首次校准与主动补查共用同一账户成交身份。
fn save_account_trades(
    path: &Path,
    account: i64,
    trades: &[AccountTrade],
) -> Result<(), AnalysisError> {
    let c = crate::writer_scope::open_writer(path)?;
    crate::writer_scope::immediate(&c, || {
        // 只在本次写事务内采用唯一的历史归属。没有委托证据也要保存成交。
        let missing: Vec<_> = trades
            .iter()
            .filter(|((_, fill, _), owner, _)| owner.is_none() && !fill.0.is_empty())
            .map(|((key, fill, _), _, _)| (key.0.clone(), fill.0.clone()))
            .collect();
        let links: std::collections::HashMap<_, _> =
            crate::execution_reads::execution_links(&c, account, &missing, true)?
                .into_iter()
                .filter_map(|(s, o, e)| Some(((s, o), e?)))
                .collect();
        let mut count = 0;
        let mut statement=c.prepare_cached("INSERT INTO account_trade(account_id,trade_key,execution_id,symbol,trade_time_us,trade_id,order_id,trade_volume,trade_price,trade_value,extra,fee,fee_currency,price_currency,value_currency,rate,reference,realized_pnl)
            VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18)
            ON CONFLICT(account_id,trade_key) DO UPDATE SET
                execution_id=coalesce(account_trade.execution_id,excluded.execution_id),
                realized_pnl=coalesce(account_trade.realized_pnl,excluded.realized_pnl),
                fee=coalesce(account_trade.fee,excluded.fee),
                fee_currency=coalesce(account_trade.fee_currency,excluded.fee_currency),
                price_currency=coalesce(account_trade.price_currency,excluded.price_currency),
                value_currency=coalesce(account_trade.value_currency,excluded.value_currency),
                rate=coalesce(account_trade.rate,excluded.rate),
                reference=coalesce(account_trade.reference,excluded.reference),
                extra=json_patch(json_patch(coalesce(account_trade.extra,'{}'),json_patch(
                        CASE WHEN account_trade.fee IS NULL AND excluded.fee IS NOT NULL
                            THEN json_object('commission',excluded.fee,'commission_asset',excluded.fee_currency) ELSE '{}' END,
                        CASE WHEN json_extract(account_trade.extra,'$.quote_asset') IS NULL AND json_type(excluded.extra,'$.quote_asset')='text'
                            THEN json_object('quote_asset',json_extract(excluded.extra,'$.quote_asset')) ELSE '{}' END)),
                    json_patch(
                        CASE WHEN json_extract(account_trade.extra,'$.multiplier') IS NULL AND json_extract(excluded.extra,'$.multiplier') IS NOT NULL
                            THEN json_object('multiplier',json_extract(excluded.extra,'$.multiplier')) ELSE '{}' END,
                        CASE WHEN json_extract(account_trade.extra,'$.is_maker') IS NULL AND json_type(excluded.extra,'$.is_maker') IN ('true','false')
                            THEN json_object('is_maker',excluded.extra->'$.is_maker') ELSE '{}' END))
            WHERE ((account_trade.execution_id IS NULL AND excluded.execution_id IS NOT NULL )
                   OR (account_trade.realized_pnl IS NULL AND excluded.realized_pnl IS NOT NULL)
                   OR (json_extract(account_trade.extra,'$.quote_asset') IS NULL AND json_type(excluded.extra,'$.quote_asset')='text')
                   OR (json_extract(account_trade.extra,'$.multiplier') IS NULL AND json_extract(excluded.extra,'$.multiplier') IS NOT NULL)
                   OR (account_trade.rate IS NULL AND excluded.rate IS NOT NULL)
                   OR (json_extract(account_trade.extra,'$.is_maker') IS NULL AND json_type(excluded.extra,'$.is_maker') IN ('true','false'))
                   OR (account_trade.fee IS NULL AND excluded.fee IS NOT NULL))
              AND account_trade.symbol=excluded.symbol
              AND (account_trade.execution_id IS NULL OR excluded.execution_id IS NULL OR account_trade.execution_id=excluded.execution_id)
              AND account_trade.trade_price=excluded.trade_price AND account_trade.trade_volume=excluded.trade_volume
              AND (account_trade.order_id IS NULL OR account_trade.order_id IN ('null','\"\"') OR account_trade.order_id=excluded.order_id)").map_err(super::sql)?;
        for ((identity, fill, info), owner, unit) in trades {
            let (symbol, day, exchange, trade_id) = identity;
            let (order, time, volume, price, value) = fill;
            let at = crate::time_us::parse(time).map_err(facts_error)?;
            let direction = match (info.offset_flag.is_empty(), info.direction.as_str()) {
                (false, "BUY") => "0",
                (false, "SELL") => "1",
                (_, value) => value,
            };
            let mut extra = json!({
                "trading_day":day, "exchange_id":exchange, "native_symbol":info.native_symbol,
                "exchange_order_id":info.exchange_order_id,"direction":direction,"offset":info.offset,
                "position_side":info.position_side,"timestamp":info.timestamp,"client_order_id":info.client_order_id,
                "commission":info.commission,"commission_asset":info.commission_asset,"hedge_flag":info.hedge_flag,
                "is_maker":info.is_maker,"quote_asset":(!info.quote_asset.is_empty()).then_some(&info.quote_asset),
                "order_sys_id":info.order_sys_id,"offset_flag":(!info.offset_flag.is_empty()).then_some(&info.offset_flag),
                "account_id":info.account_id,"multiplier":unit
            });
            extra.as_object_mut().unwrap().retain(|_, v| !v.is_null());
            let id = trade_key(symbol, trade_id, exchange, day)
                .ok_or_else(|| facts_error("柜台成交缺少身份"))?;
            let execution = owner
                .as_ref()
                .or_else(|| links.get(&(symbol.clone(), order.clone())));
            let conversion = match (&info.conversion, execution) {
                (Some(v), _) => Some((
                    v.0.clone(),
                    v.1.clone(),
                    v.2,
                    conversion_reference(v).to_string(),
                )),
                (None, Some(execution)) => {
                    frozen_conversion(&c, account, execution, symbol, order, &id)?
                }
                (None, None) => None,
            };
            let conversion = conversion.as_ref();
            count += statement
                .execute(params![
                    account,
                    id,
                    execution,
                    symbol,
                    at,
                    json!(info.native_trade_id.as_ref().unwrap_or(trade_id)).to_string(),
                    json!(order).to_string(),
                    volume,
                    price,
                    value,
                    extra.to_string(),
                    info.commission,
                    (!info.commission_asset.is_empty()).then_some(&info.commission_asset),
                    conversion.map(|v| &v.0),
                    conversion.map(|v| &v.1),
                    conversion.map(|v| v.2),
                    conversion.map(|v| &v.3),
                    info.realized_pnl
                ])
                .map_err(super::sql)?;
        }
        if count > 0 {
            c.execute("INSERT INTO account_analysis(account_id,source_version,dirty_record) VALUES(?1,1,0)
            ON CONFLICT(account_id) DO UPDATE SET source_version=source_version+1,dirty_record=0,requested=1,failures=0,retry_at_us=0,error=NULL",[account]).map_err(super::sql)?;
        }
        Ok(())
    })
}
