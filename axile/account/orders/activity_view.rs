//! 订阅只读本地记录。显式同步才查询交易接口，不以查询失败覆盖原有事实。
use super::{optional, pb, public_order, text, Account, Broker, Result, Topic};
use axile_accounting::activity::{TradeRow, CANCELED, EXPIRED, REJECTED};
use axile_accounting::market::MarketSchedule;
use std::{cmp::Reverse, sync::atomic::Ordering};

fn trade(
    ((symbol, day, exchange, id), (order, time, volume, price, value), info): TradeRow,
) -> pb::LiveTrade {
    pb::LiveTrade {
        trade_id: info.native_trade_id.unwrap_or(id),
        order_id: order,
        symbol,
        direction: info.direction,
        offset: text(&info.offset),
        time,
        price,
        volume,
        value,
        trading_day: text(&day),
        exchange_id: text(&exchange),
        hedge_flag: text(&info.hedge_flag),
        order_sys_id: text(&info.order_sys_id),
        client_order_id: text(&info.client_order_id),
        exchange_order_id: text(&info.exchange_order_id),
        native_symbol: text(&info.native_symbol),
        realized_pnl: info.realized_pnl,
        commission: info.commission,
        commission_asset: text(&info.commission_asset),
        position_side: text(&info.position_side),
    }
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
        broker: &Broker,
        symbol: &str,
        orders: bool,
        trades: bool,
    ) -> Result<Vec<String>> {
        let target = optional(symbol);
        let name = target.unwrap_or("账户");
        let mut order_errors = Vec::new();
        let mut trade_errors = Vec::new();
        let mut failures = Vec::new();
        let mut labels = Vec::new();
        let mut record = |label: &'static str, result: Result<usize>, errors: &mut Vec<String>| {
            labels.push(label);
            match result {
                Ok(n) if n >= 1000 => {
                    errors.push(format!("{name}{label}记录较多，查询结果可能被交易接口截断"))
                }
                Ok(_) => {}
                Err(error) => {
                    if let Some(block) = error.quota_block {
                        let status = if block.nested { "中断" } else { "未发送" };
                        errors.push(format!(
                            "{name}{label}核对{status}，{}，保留最后观测记录",
                            error.message
                        ));
                        failures.push(block.failure);
                    } else {
                        errors.push(format!("{name}{label}核对失败，保留最后观测记录"));
                    }
                }
            }
        };
        // 仅同一轮全账户核对可传回插件提供的成交发现信息，失败或旧插件仍独立查询。
        let mut discovery = serde_json::Value::Null;
        if orders {
            let result = broker.recent_orders(target).map(|response| {
                if trades && target.is_none() {
                    discovery = response.value["trade_discovery"].clone();
                }
                let rows = response.orders;
                let count = rows.len();
                let mut book = self.ledger.lock();
                for order in rows {
                    book.observe_order(order);
                }
                count
            });
            record("委托", result, &mut order_errors);
        }
        if trades {
            let result = broker.sync_trades(target, &mut trade_errors, &discovery);
            record("成交", result, &mut trade_errors);
        }
        let scope = match self.market_schedule {
            MarketSchedule::CnStock => "股票账户当前可查询记录 + 本次连接观测",
            MarketSchedule::CnFutures => "柜台当前交易日记录 + 本次连接观测",
            _ if target.is_some() => "指定品种近期记录 + 本次连接观测",
            _ => "交易接口返回的近期账户记录 + 本次连接观测",
        };
        let errors = order_errors.iter().chain(&trade_errors).cloned().collect();
        self.ledger.write(|book| {
            for failure in failures {
                book.record_failure(failure);
            }
            book.mark_query(
                symbol.into(),
                format!("{}：{scope}", labels.join("、")),
                self.clock.now(),
                orders.then_some(order_errors),
                trades.then_some(trade_errors),
            )
        });
        self.notify(Topic::Activity);
        Ok(errors)
    }

    pub(in crate::runtime) fn activity(
        &self,
        symbol: &str,
        limit: usize,
    ) -> Result<pb::AccountActivity> {
        let ((mut orders, mut trades, mut failures, started, capacity, dropped, query), symbols) =
            self.ledger.read(|book| {
                (
                    book.activity_snapshot(optional(symbol)),
                    book.activity_symbols(),
                )
            });
        let (scope, mut errors, queried) = match query {
            Some(query) => {
                let mut errors = query.order_errors;
                errors.extend(query.trade_errors);
                (query.scope, errors, Some(query.time))
            }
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
        orders.sort_by_cached_key(|r| Reverse((time(&r.info.created), r.key.1.clone())));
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
                .filter(|o| matches!(o.status.as_str(), CANCELED | REJECTED | EXPIRED))
                .take(limit)
                .map(|o| public_order(o, None)),
        );
        self.link_orders(&mut rows)?;
        let trades = trades.into_iter().take(limit).map(trade).collect();
        let failures = failures
            .into_iter()
            .take(limit)
            .map(
                |(event_id, operation, outcome, symbol, order_id, message, time)| {
                    pb::OperationFailure {
                        event_id,
                        operation,
                        outcome: Some(outcome),
                        symbol,
                        order_id,
                        message,
                        time,
                    }
                },
            )
            .collect();
        Ok(pb::AccountActivity {
            broker_type: self.plugin.id().into(),
            ended_orders: rows.split_off(split),
            orders: rows,
            trades,
            failures,
            scope,
            started_at: Some(started),
            sampled_at: String::new(),
            queried_at: queried,
            errors,
            symbols,
            limit: limit as u32,
            truncated,
            generation: self.generation.load(Ordering::Acquire),
            instance_id: self.session_id(),
        })
    }
}
