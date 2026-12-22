//! Vendor threads publish directly into the account's native ledger and price cache.
use super::*;
use crate::runtime::{
    ledger::{OrderData, TradeData},
    price::PriceData,
};
use axile_accounting::resident::TradeTerms;

impl Host {
    pub(super) fn step(&self, name: &str, status: &str, details: &Value) -> Result<()> {
        if let Some(account) = self.account.upgrade() {
            account.progress_step(name, status, details);
        } else if let Some(sender) = self.progress.lock().unwrap().as_ref() {
            let _ = sender.send(json!({"id":name,"status":status,"details":details}));
        }
        Ok(())
    }
}

fn disconnect(a: &Account, reason: &str) {
    a.ledger.capture_invalidated(a.ledger.lock());
    a.ledger
        .lock()
        .disconnect(Some(reason.into()), Some(a.clock.now()));
    a.disconnect_execution(reason.into());
    let _ = a.risk.interrupt();
    a.session_changed();
    a.orders_changed();
}

unsafe fn deliver(ctx: Ptr, f: impl FnOnce(&Host, &Arc<Account>) -> Result<()>) -> i32 {
    let host = &*ctx.cast::<Host>();
    if !host.active.load(Ordering::Acquire) {
        return -1;
    }
    let Some(account) = host.account.upgrade() else {
        return 0;
    };
    if let Err(issue) = f(host, &account) {
        disconnect(&account, &issue.message);
        return -1;
    }
    0
}

fn check_day(a: &Account, day: &str) -> Result<()> {
    if !day.is_empty() && day != a.ledger.lock().current_trading_day() {
        return Err(Error::unavailable("回报交易日与当前会话不一致"));
    }
    Ok(())
}

pub(super) fn accept_order(a: &Account, row: OrderRow) -> Result<()> {
    check_day(a, &row.2.trading_day)?;
    let before = a.ledger.cursor();
    let snapshot = a.ledger.replay().map(|r| (r, OrderData::from(row.clone())));
    let accepted = a
        .ledger
        .lock()
        .accept_report(row, None, false, false, None, a.clock.now())?;
    if let Some((r, row)) = snapshot.filter(|_| accepted) {
        r.capture_order(&a.ledger.lock(), &row, "report");
    }
    if a.ledger.finish(before)? {
        a.orders_changed();
    }
    Ok(())
}

pub(super) fn accept_trade(
    a: &Account,
    fill: TradeRow,
    order: Option<OrderRow>,
    asset: &str,
    unit: Option<f64>,
) -> Result<()> {
    check_day(a, &fill.0 .1)?;
    if let Some(o) = &order {
        check_day(a, &o.2.trading_day)?;
        if o.0 .0 != fill.0 .0 || o.0 .1 != fill.1 .0 {
            return Err(Error::invalid("成交与配对委托身份不符"));
        }
    }
    let terms = if a.descriptor()["valuation"] == "wallet" {
        TradeTerms::Wallet(asset.into())
    } else {
        if a.descriptor()["settlement_queries"] == true && fill.0 .2.is_empty() {
            return Err(Error::invalid("成交缺少交易所编号"));
        }
        TradeTerms::Instrument {
            unit,
            cash_stock: a.market_schedule == axile_accounting::market::MarketSchedule::CnStock,
            require_close_split: a.descriptor()["check_orders"] == true,
        }
    };
    let mut before = a.ledger.cursor();
    let snapshot = a.ledger.replay().map(|r| {
        (
            r,
            TradeData { row: fill.clone() },
            order.clone().map(OrderData::from),
        )
    });
    let accepted = a
        .ledger
        .lock()
        .record_trade(fill, terms, order.map(|o| (o, a.clock.now())))?;
    if let Some((r, fill, order)) = snapshot {
        r.capture_fill(
            &a.ledger.lock(),
            &fill,
            order.as_ref(),
            accepted,
            &mut before.1,
        );
    }
    if a.ledger.finish(before)? {
        a.orders_changed();
    }
    Ok(())
}

pub(super) fn accept_quote(host: &Host, a: &Account, q: &PriceData) -> Result<()> {
    let quotes = a.quotes.lock().unwrap().clone();
    if a.descriptor()["settlement_queries"] == true {
        let day = a.ledger.lock().current_trading_day().to_owned();
        if q.trading_day != day {
            if !day.is_empty() && q.trading_day > day {
                return Err(Error::unavailable("行情交易日变化，需要重建会话"));
            }
            return Ok(());
        }
        if !quotes.update_ctp(q, false).0 {
            return Ok(());
        }
    } else {
        quotes.update(q, true, true);
    }
    if let Some(r) = a.ledger.replay() {
        r.quote(q);
    }
    host.streams.quote(q);
    a.changed("QUOTE");
    Ok(())
}

unsafe extern "C" fn on_order(ctx: Ptr, r: *const AxOrder) -> i32 {
    deliver(ctx, |host, a| {
        let row = r.as_ref().ok_or_else(|| Error::invalid("缺少委托回报"))?;
        accept_order(a, rows::order(row, &host.clock)?)
    })
}
unsafe extern "C" fn on_trade(ctx: Ptr, r: *const AxTrade, o: *const AxOrder) -> i32 {
    deliver(ctx, |host, a| {
        let fill = r.as_ref().ok_or_else(|| Error::invalid("缺少成交回报"))?;
        accept_trade(
            a,
            rows::trade(fill, &host.clock)?,
            o.as_ref()
                .map(|v| rows::order(v, &host.clock))
                .transpose()?,
            text(&fill.quote_asset)?,
            (fill.unit > 0.).then_some(fill.unit),
        )
    })
}
unsafe extern "C" fn on_quote(ctx: Ptr, r: *const AxQuote) -> i32 {
    deliver(ctx, |host, a| {
        let q = r.as_ref().ok_or_else(|| Error::invalid("缺少行情回报"))?;
        accept_quote(host, a, &rows::quote(q, &host.clock)?)
    })
}
unsafe extern "C" fn event(ctx: Ptr, name: S, data: S) -> i32 {
    if matches!(text(&name), Ok("step")) {
        let h = &*ctx.cast::<Host>();
        if !h.active.load(Ordering::Acquire) {
            return -1;
        }
        return match decode(&data).and_then(|data| {
            let id = data["id"]
                .as_str()
                .ok_or_else(|| Error::invalid("缺少步骤"))?;
            let status = data["status"]
                .as_str()
                .ok_or_else(|| Error::invalid("缺少步骤状态"))?;
            h.step(id, status, &data["details"])
        }) {
            Ok(()) => 0,
            Err(_) => -1,
        };
    }
    deliver(ctx, |host, a| {
        let data = decode(&data)?;
        let string = |key: &str| {
            data[key]
                .as_str()
                .ok_or_else(|| Error::invalid("交易接口事件字段缺失"))
        };
        match text(&name)? {
            "observation" => a.observe(data),
            "market_changed" => a.changed("MARKET"),
            "trading_day" => {
                let day = string("day")?;
                if a.ledger.trading_day(day.into())? {
                    a.disconnect_execution("交易日切换，等待账户同步".into());
                    a.risk.interrupt()?;
                    a.session_changed();
                }
            }
            "disconnected" => disconnect(a, string("message")?),
            "uncertain" => {
                a.ledger.invalidate_orders(string("message")?);
                a.orders_changed();
                a.session_changed();
            }
            "invalidate" => {
                a.ledger.lock().invalidate();
                a.changed("BALANCE");
            }
            "cancel_rejected" => {
                a.ledger.lock().record_failure((
                    string("event_id")?.into(),
                    "cancel_order".into(),
                    "rejected".into(),
                    string("symbol")?.into(),
                    Some(string("order_id")?.into()),
                    string("message")?.into(),
                    a.clock.now(),
                ));
                a.changed("FAILURE");
            }
            "wallet" => {
                let (mut balances, mut positions, time, order) = serde_json::from_value(data)?;
                if a.ledger
                    .lock()
                    .wallet_update(&mut balances, &mut positions, time, order)?
                {
                    if let Some(r) = a.ledger.replay() {
                        r.capture_wallet(&positions, &balances);
                    }
                    a.changed("BALANCE");
                }
            }
            "mark" => {
                let (symbol, price, time) = serde_json::from_value(data)?;
                a.quotes
                    .lock()
                    .unwrap()
                    .mark(symbol, price, time, a.clock.ms());
                a.changed("QUOTE");
            }
            "clear_marks" => {
                a.quotes.lock().unwrap().clear_marks(data.as_str());
                a.changed("QUOTE");
            }
            "clear_books" => {
                a.quotes.lock().unwrap().clear_books();
                a.changed("QUOTE");
            }
            "market_trade" => {
                let (symbol, time, price, quantity, maker): (String, i64, f64, f64, bool) =
                    serde_json::from_value(data)?;
                if let Some(r) = a.ledger.replay() {
                    r.observe(&format!("/market_trade/{symbol}"),|_|Some(json!({"symbol":symbol,"price":price,"quantity":quantity,"source_time_us":time.checked_mul(1000)?,"is_maker":maker})));
                }
                host.streams
                    .trade(&symbol, (time, price, quantity, Some(maker)));
            }
            _ => return Err(Error::invalid("未知交易接口事件")),
        }
        Ok(())
    })
}

unsafe extern "C" fn now_ms(ctx: Ptr) -> i64 {
    (*ctx.cast::<Host>()).clock.ms()
}

pub(super) fn callbacks(ctx: Ptr) -> AxHost {
    AxHost {
        ctx,
        now_ms: Some(now_ms),
        order: Some(on_order),
        trade: Some(on_trade),
        quote: Some(on_quote),
        event: Some(event),
        lookup: Some(lookup),
    }
}

unsafe extern "C" fn lookup(ctx: Ptr, name: S, data: S, reply: *const AxCall) -> i32 {
    let host = &*ctx.cast::<Host>();
    let read = || -> Result<Value> {
        let a = host
            .account
            .upgrade()
            .ok_or_else(|| Error::unavailable("账户已关闭"))?;
        let mut args = decode(&data)?;
        let symbols = serde_json::from_value::<Vec<String>>(args["symbols"].take())?;
        match text(&name)? {
            "catalog" => Ok(json!(a.resolve(&symbols, "", true)?)),
            "signal_parameters" => a.contract_parameters(args["account_id"].as_i64(), symbols),
            _ => Err(Error::invalid("未知的账户资料查询")),
        }
    };
    match read() {
        Ok(v) => {
            (*reply).result.unwrap()((*reply).ctx, S::borrow(&v.to_string()));
            0
        }
        Err(e) => {
            (*reply).error.unwrap()((*reply).ctx, S::borrow(&e.details.to_string()));
            -1
        }
    }
}
