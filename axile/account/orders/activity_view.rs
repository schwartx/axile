//! 订阅只读本地记录。显式同步才查询交易接口，不以查询失败覆盖原有事实。
use super::{optional, public_order, Account, Result, Topic};
use axile_accounting::activity::{TradeRow, CANCELED, EXPIRED, REJECTED};
use axile_accounting::market::MarketSchedule;
use serde_json::{json, Value};
use std::{cmp::Reverse, sync::atomic::Ordering};

fn trade(
    ((symbol, day, exchange, id), (order, time, volume, price, value), info, raw): &TradeRow,
) -> Value {
    json!({"trade_id":info.native_trade_id.as_ref().unwrap_or(id),"raw":raw.for_display(),"order_id":order,"symbol":symbol,
        "direction":info.direction,"offset":optional(&info.offset),"time":time,"price":price,"volume":volume,"value":value,
        "trading_day":optional(day),"exchange_id":optional(exchange),"hedge_flag":optional(&info.hedge_flag),
        "order_sys_id":optional(&info.order_sys_id),"client_order_id":optional(&info.client_order_id),
        "exchange_order_id":optional(&info.exchange_order_id),"native_symbol":optional(&info.native_symbol),
        "commission":info.commission,"commission_asset":optional(&info.commission_asset),"position_side":optional(&info.position_side)})
}

fn time(s: &str) -> i64 {
    let stamp = s.replacen(' ', "T", 1);
    chrono::DateTime::parse_from_rfc3339(&stamp)
        .or_else(|_| chrono::DateTime::parse_from_rfc3339(&format!("{stamp}+08:00")))
        .map_or(0, |v| v.timestamp_micros())
}

impl Account {
    pub(in crate::runtime) fn sync_activity(
        &self,
        symbol: &str,
        orders: bool,
        trades: bool,
    ) -> Result<Vec<String>> {
        let broker = self.broker()?;
        let target = optional(symbol);
        let name = target.unwrap_or("账户");
        let mut errors = Vec::new();
        let mut labels = Vec::new();
        let mut record = |label: &'static str, result: Result<usize>, errors: &mut Vec<String>| {
            labels.push(label);
            match result {
                Ok(n) if n >= 1000 => {
                    errors.push(format!("{name}{label}记录较多，查询结果可能被交易接口截断"))
                }
                Ok(_) => {}
                Err(_) => errors.push(format!("{name}{label}核对失败，保留最后观测记录")),
            }
        };
        if orders {
            let result = broker.recent_orders(target).map(|rows| {
                let count = rows.len();
                let mut book = self.ledger.lock();
                for order in rows {
                    book.observe_order(order);
                }
                count
            });
            record("委托", result, &mut errors);
        }
        if trades {
            let result = broker.sync_trades(target, &mut errors);
            record("成交", result, &mut errors);
        }
        let scope = match self.market_schedule {
            MarketSchedule::CnStock => "股票账户当前可查询记录 + 本次连接观测",
            MarketSchedule::CnFutures => "柜台当前交易日记录 + 本次连接观测",
            _ if target.is_some() => "指定品种近期记录 + 本次连接观测",
            _ => "交易接口返回的近期账户记录 + 本次连接观测",
        };
        self.ledger.write(|book| {
            book.mark_query(
                symbol.into(),
                (
                    format!("{}：{scope}", labels.join("、")),
                    errors.clone(),
                    self.clock.now(),
                ),
            )
        });
        self.notify(Topic::Activity);
        Ok(errors)
    }

    pub(in crate::runtime) fn activity(&self, symbol: &str, limit: usize) -> Result<Value> {
        let ((mut orders, mut trades, mut failures, started, capacity, dropped, query), symbols) =
            self.ledger.read(|book| {
                (
                    book.activity_snapshot(optional(symbol)),
                    book.activity_symbols(),
                )
            });
        let (scope, mut errors, queried) = match query {
            Some((scope, errors, time)) => (scope, errors, Some(time)),
            None => (
                "本次连接观测记录，尚未核对交易接口记录".into(),
                Vec::new(),
                None,
            ),
        };
        if dropped {
            errors.push(format!("本次连接记录较多，每类仅保留最近{capacity}笔"));
        }
        let truncated = orders.len().max(trades.len()).max(failures.len()) > limit;
        orders.sort_by_cached_key(|r| Reverse((time(&r.1 .7), r.0 .1.clone())));
        trades.sort_by_cached_key(|r| Reverse((time(&r.1 .1), r.0 .3.clone())));
        failures.sort_by_cached_key(|r| Reverse((time(&r.6), r.0.clone())));
        let mut rows: Vec<_> = orders
            .iter()
            .take(limit)
            .map(|o| public_order(o, None))
            .collect();
        let split = rows.len();
        rows.extend(
            orders
                .iter()
                .filter(|o| matches!(o.1 .4.as_str(), CANCELED | REJECTED | EXPIRED))
                .take(limit)
                .map(|o| public_order(o, None)),
        );
        self.link_orders(&mut rows)?;
        let trades: Vec<_> = trades.iter().take(limit).map(trade).collect();
        let failures:Vec<_>=failures.into_iter().take(limit).map(|(id,operation,outcome,symbol,order_id,message,time)|json!({
            "event_id":id,"operation":operation,"outcome":outcome,"symbol":symbol,"order_id":order_id,"message":message,"time":time})).collect();
        Ok(
            json!({"broker_type":self.broker_type,"orders":&rows[..split],"ended_orders":&rows[split..],"trades":trades,"failures":failures,
            "scope":scope,"started_at":started,"sampled_at":self.clock.now(),"queried_at":queried,"errors":errors,"symbols":symbols,
            "limit":limit,"truncated":truncated,"generation":self.generation.load(Ordering::Acquire),"instance_id":self.session_id()}),
        )
    }
}
