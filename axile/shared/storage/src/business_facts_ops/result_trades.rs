//! 账户成交按柜台身份写入，可独立于执行记录存在。
use super::facts_error;
use crate::error::AnalysisError;
use axile_accounting::{assets::Conversion, resident::AccountTrade};
use rusqlite::Connection;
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

/// 实时回报、首次校准与主动补查共用同一账户成交身份。
fn save_account_trades(
    path: &Path,
    account: i64,
    trades: &[AccountTrade],
) -> Result<(), AnalysisError> {
    use rusqlite::params;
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
                extra=json_patch(coalesce(account_trade.extra,'{}'),json_patch(json_patch(
                    CASE WHEN account_trade.fee IS NULL AND excluded.fee IS NOT NULL
                        THEN json_object('commission',excluded.fee,'commission_asset',excluded.fee_currency) ELSE '{}' END,
                    CASE WHEN json_extract(account_trade.extra,'$.multiplier') IS NULL AND json_extract(excluded.extra,'$.multiplier') IS NOT NULL
                        THEN json_object('multiplier',json_extract(excluded.extra,'$.multiplier')) ELSE '{}' END),
                    CASE WHEN json_type(account_trade.extra,'$.is_maker') IS NULL
                              AND json_type(excluded.extra,'$.is_maker') IN ('true','false')
                              AND account_trade.order_id=excluded.order_id
                              AND account_trade.trade_time_us=excluded.trade_time_us
                        THEN json_object('is_maker',json(json_type(excluded.extra,'$.is_maker'))) ELSE '{}' END))
            WHERE ((account_trade.execution_id IS NULL AND excluded.execution_id IS NOT NULL )
                   OR (account_trade.realized_pnl IS NULL AND excluded.realized_pnl IS NOT NULL)
                   OR (json_extract(account_trade.extra,'$.multiplier') IS NULL AND json_extract(excluded.extra,'$.multiplier') IS NOT NULL)
                   OR (json_type(account_trade.extra,'$.is_maker') IS NULL
                              AND json_type(excluded.extra,'$.is_maker') IN ('true','false')
                              AND account_trade.order_id=excluded.order_id
                              AND account_trade.trade_time_us=excluded.trade_time_us)
                   OR (account_trade.rate IS NULL AND excluded.rate IS NOT NULL)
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
            let conversion = info.conversion.as_ref();
            let execution = owner
                .as_ref()
                .or_else(|| links.get(&(symbol.clone(), order.clone())));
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
                    conversion.map(|v| conversion_reference(v).to_string()),
                    info.realized_pnl
                ])
                .map_err(super::sql)?;
            // 重启后补查的成交没有内存委托。只从原执行的唯一同向委托找回整份换算，
            // 重放时也允许修复旧行，已记录的证据及历史归属不变。
            if let (None, Some(execution), "BUY" | "SELL") = (conversion, execution, direction) {
                if !order.trim().is_empty() {
                    count += c
                        .prepare_cached(include_str!("restore_order_conversion.sql"))
                        .and_then(|mut restore| {
                            restore.execute(params![
                                account, execution, symbol, order, id, volume, price, direction
                            ])
                        })
                        .map_err(super::sql)?;
                }
            }
            // 成交计价币种只供盈亏核对，不能单独填入整组换算字段。
            // 先尝试恢复原委托换算，再按完整成交身份补充尚缺的证据。
            if conversion.is_none()
                && info.realized_pnl.is_some()
                && !order.trim().is_empty()
                && !info.quote_asset.trim().is_empty()
            {
                count += c
                    .prepare_cached(
                        "UPDATE account_trade SET extra=json_set(extra,'$.quote_asset',?1)
                         WHERE account_id=?2 AND trade_key=?3 AND symbol=?4 AND order_id=?5
                           AND trade_time_us=?6 AND trade_volume=?7 AND trade_price=?8
                           AND realized_pnl=?9 AND json_extract(extra,'$.direction')=?10
                           AND supplement IS NULL AND price_currency IS NULL
                           AND json_type(extra,'$.quote_asset') IS NULL",
                    )
                    .and_then(|mut update| {
                        update.execute(params![
                            info.quote_asset,
                            account,
                            id,
                            symbol,
                            json!(order).to_string(),
                            at,
                            volume,
                            price,
                            info.realized_pnl,
                            direction
                        ])
                    })
                    .map_err(super::sql)?;
            }
        }
        if count > 0 {
            c.execute("INSERT INTO account_analysis(account_id,source_version,dirty_record) VALUES(?1,1,0)
            ON CONFLICT(account_id) DO UPDATE SET source_version=source_version+1,dirty_record=0,requested=1,failures=0,retry_at_us=0,error=NULL",[account]).map_err(super::sql)?;
        }
        Ok(())
    })
}
