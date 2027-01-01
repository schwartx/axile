//! Vendor threads publish directly into the account's native ledger and price cache.
use super::*;
use crate::runtime::trace;
use crate::runtime::{price::PriceData, Topic};
use axile_accounting::resident::{Resident, TradeTerms};
use std::collections::HashSet;

impl Host {
    fn set_read_only_orders(&self, a: &Account, data: Value) -> Result<()> {
        let mut next: ReadOnlyOrders = serde_json::from_value(data)?;
        let mut keys = HashSet::new();
        for order in &next.rows {
            if order.symbol.is_empty()
                || order.order_id.is_empty()
                || !keys.insert((&order.symbol, &order.order_id))
                || order.status.is_empty()
                || axile_accounting::activity::active(&order.status)
                || axile_accounting::activity::terminal(&order.status)
                || order.execution_id.is_some()
                || order.volume < 0.
                || !(0.0..=order.volume).contains(&order.remaining_volume)
            {
                return Err(Error::invalid("只读委托快照无效"));
            }
        }
        let mut view = self.read_only_orders.lock().unwrap();
        if next.rows != view.rows || next.error != view.error {
            next.revision = view.revision + 1;
            *view = next;
            // Serialize the snapshot with resident re-arming. These orders
            // cannot be represented in the ordinary execution ledger.
            a.plugins
                .invalidate_where(|contract| view.check(contract).is_err());
            drop(view);
            a.plugins.refresh();
            a.notify(Topic::Orders);
        }
        Ok(())
    }

    pub(super) fn accept_quote(
        &self,
        a: &Account,
        mut q: PriceData,
        source: QuoteSource,
    ) -> Result<Option<PriceData>> {
        let settlement = a.plugin.manifest["settlement_queries"] == true;
        if settlement {
            let day = a.ledger.lock().current_trading_day().to_owned();
            if q.trading_day != day {
                if !day.is_empty() && q.trading_day > day {
                    return Err(Error::unavailable("行情交易日变化，需要重建会话"));
                }
                return Ok(None);
            }
        }
        let at = a.clock.time_us();
        let pushed = !matches!(source, QuoteSource::Query);
        let protected = pushed && a.conditional.has_active();
        let (feed, listener) = a.plugins.quote_sinks(&q.row.0, pushed);
        let validation = ((protected || listener.is_some())
            && !q.valuation_reference
            && q.valid_until_us.is_none_or(|until| at < until)
            && q.freshness_error(at as f64 / 1e6).is_none())
        .then(|| crate::runtime::price::validation::Validation::push(a, at));
        // 保护组按行情写入缓存的顺序判断触发，再交给策略。
        let session = validation.as_ref().and_then(|_| {
            let now = crate::runtime::clock::local(at);
            a.market_schedule
                .regular_session(&q.row.0, now)
                .ok()
                .filter(|s| {
                    s.allows(now)
                        && s.opens
                            .is_none_or(|start| q.timestamp >= start.timestamp_millis())
                })
        });
        let monitor = protected && session.is_some();
        let mut groups = monitor.then(|| a.conditional.book.lock().unwrap());
        let push = pushed
            .then(|| self.quotes.observe(&mut q, settlement))
            .flatten();
        if (pushed && push.is_none()) || (!pushed && !self.quotes.apply(&mut q, settlement)) {
            // 本地柜台按本次查询的盘口撮合，不能用宿主缓存掩盖行情回退。
            if a.plugin.manifest["signal"] == true && !pushed {
                return Err(Error::unavailable(format!("{} 模拟行情时间回退", q.row.0)));
            }
            return Ok(self.quotes.get(&q.row.0));
        }
        if let Some(r) = a.ledger.replay() {
            r.quote(&q);
        }
        if let (Some(book), Some(v)) = (&mut groups, &validation) {
            book.quote(a, &q, v, at.div_euclid(1000));
        }
        // Snapshot reads can update cumulative volume, never trigger a strategy.
        let snapshot = if let Some(q) = push {
            if let (Some(deliver), Some(v)) = (listener, validation) {
                if v.error(&q.row.0, Some(&q), "sizing").is_none() {
                    deliver(q.clone(), session);
                }
            }
            drop(groups);
            if let Some(feed) = feed {
                feed.lock().unwrap().quote(&q);
            }
            None
        } else {
            if let Some(feed) = feed {
                feed.lock().unwrap().snapshot(&q);
            }
            Some(q)
        };
        // 钱包按标记价估值，盘口推送不会改变权益。
        if a.plugin.descriptor()["valuation"] != "wallet" {
            a.notify(Topic::Estimate);
        }
        Ok(snapshot)
    }

    pub(super) fn step(&self, name: &str, status: &str, details: &Value) {
        if let Some(account) = self.account.read().unwrap().upgrade() {
            account.progress_step(name, status, details);
        } else if let Some(sender) = self.progress.lock().unwrap().as_ref() {
            let _ = sender.send(json!({"id":name,"status":status,"details":details}));
        }
    }
}

fn disconnect(a: &Account, reason: &str) {
    a.ledger.disconnect(Some(reason.into()), a.clock.now());
    a.disconnect_execution(reason.into());
    a.risk.interrupt();
    a.session_changed();
}

unsafe fn deliver(ctx: Ptr, f: impl FnOnce(&Host, &Arc<Account>) -> Result<()>) -> i32 {
    let host = &*ctx.cast::<Host>();
    let owner = host.account.read().unwrap();
    let Some(account) = owner.upgrade() else {
        return 0;
    };
    if let Err(issue) = f(host, &account) {
        disconnect(&account, &issue.message);
        return -1;
    }
    0
}

pub(super) fn check_day(book: &axile_accounting::resident::Resident, day: &str) -> Result<()> {
    if !day.is_empty() && day != book.current_trading_day() {
        return Err(Error::unavailable("回报交易日与当前会话不一致"));
    }
    Ok(())
}

impl Account {
    pub(super) fn apply_orders(
        &self,
        symbol: Option<&str>,
        apply: impl FnOnce(&mut Resident, &mut crate::runtime::replay::Cursor) -> Result<()>,
    ) -> Result<()> {
        let ((), changed) = self.ledger.apply_report(symbol, apply)?;
        if changed {
            self.orders_changed();
        }
        Ok(())
    }
}

pub(super) fn accept_order(a: &Account, row: OrderRow, watermark: Option<u64>) -> Result<()> {
    a.apply_orders(Some(&row.key.0.clone()), |book, _| {
        check_day(book, &row.info.trading_day)?;
        trace::report(
            || book.report_leg(&row.key, trace::pending),
            || {
                // @trace 收到委托回报
                trace!();
            },
        );
        let snapshot = a.ledger.replay().map(|r| (r, row.key.clone()));
        let accepted = book.accept_report(row, watermark, a.clock.now())?;
        if let Some((r, key)) = snapshot.filter(|_| accepted) {
            r.capture_order(book, &key, None, "report");
        }
        Ok(())
    })
}

pub(super) fn accept_trade(
    a: &Account,
    Fill { row: fill, unit }: Fill,
    order: Option<OrderRow>,
) -> Result<()> {
    let symbol = order
        .as_ref()
        .is_none_or(|o| o.key.0 == fill.0 .0)
        .then(|| fill.0 .0.clone());
    a.apply_orders(symbol.as_deref(), |book, cursor| {
        check_day(book, &fill.0 .1)?;
        if let Some(o) = &order {
            check_day(book, &o.info.trading_day)?;
        }
        trace::report(
            || {
                let id = book.trade_order(&fill)?;
                let key = (fill.0 .0.clone(), id);
                let current = book
                    .order_execution(&key)
                    .map(|owner| book.execution() == Some(owner));
                let symbol = &key.0;
                let maker = fill.2.is_maker;
                // @trace $成交归属
                trace!(symbol, current, maker);
                book.report_leg(&key, trace::pending)
            },
            || {
                // @trace 收到成交回报
                trace!();
            },
        );
        let terms = if a.plugin.descriptor()["valuation"] == "wallet" {
            TradeTerms::Wallet(fill.2.quote_asset.clone())
        } else {
            if a.plugin.manifest["settlement_queries"] == true && fill.0 .2.is_empty() {
                return Err(Error::invalid("成交缺少交易所编号"));
            }
            TradeTerms::Instrument {
                unit,
                cash_stock: a.market_schedule == axile_accounting::market::MarketSchedule::CnStock,
                require_close_split: a.plugin.manifest["settlement_queries"] == true,
            }
        };
        let snapshot = a
            .ledger
            .replay()
            .map(|r| (r, fill.clone(), order.as_ref().map(|o| o.key.clone())));
        let accepted = book.record_trade_with_trace(
            fill,
            terms,
            order.map(|o| (o, a.clock.now())),
            trace::pending,
        )?;
        // @trace 账本本次采纳成交回报 {accepted}
        trace!(accepted);
        if let Some((r, fill, order)) = snapshot {
            r.capture_fill(book, &fill, order.as_ref(), None, accepted, cursor);
        }
        Ok(())
    })
}

unsafe extern "C" fn on_order(ctx: Ptr, r: *const AxOrder) -> i32 {
    deliver(ctx, |host, a| {
        let row = r.as_ref().ok_or_else(|| Error::invalid("缺少委托回报"))?;
        trace::callback(
            || {
                trace!(
                    symbol = text(&row.symbol).ok(),
                    order = text(&row.order_id).ok(),
                    status = text(&row.status).ok(),
                    row.volume,
                    row.price
                )
            },
            || accept_order(a, rows::order(row, &host.clock)?, None),
        )
    })
}
unsafe extern "C" fn on_trade(ctx: Ptr, r: *const AxTrade, o: *const AxOrder) -> i32 {
    deliver(ctx, |host, a| {
        let fill = r.as_ref().ok_or_else(|| Error::invalid("缺少成交回报"))?;
        trace::callback(
            || {
                trace!(
                    symbol = text(&fill.symbol).ok(),
                    order = text(&fill.order_id).ok(),
                    trade_id = text(&fill.trade_id).ok(),
                    fill.volume,
                    fill.price
                )
            },
            || {
                accept_trade(
                    a,
                    rows::trade(fill, host.trade_maker)?,
                    o.as_ref()
                        .map(|v| rows::order(v, &host.clock))
                        .transpose()?,
                )
            },
        )
    })
}
unsafe extern "C" fn on_quote(ctx: Ptr, r: *const AxQuote) -> i32 {
    let target = (&*ctx.cast::<Host>()).forward.upgrade();
    let ctx = target.as_ref().map_or(ctx, |b| b.host.callbacks.ctx);
    deliver(ctx, |host, a| {
        let q = r.as_ref().ok_or_else(|| Error::invalid("缺少行情回报"))?;
        host.accept_quote(a, rows::quote(q, &host.clock)?, QuoteSource::Push)
            .map(drop)
    })
}
unsafe extern "C" fn on_mark(ctx: Ptr, row: *const AxMark) -> i32 {
    let simulation = (&*ctx.cast::<Host>()).simulation.as_ref();
    let ctx = simulation.map_or(ctx, |target| target.host.callbacks.ctx);
    deliver(ctx, |host, a| {
        let row = row.as_ref().ok_or_else(|| Error::invalid("缺少标记价"))?;
        let symbol = text(&row.symbol)?;
        if symbol.is_empty() || !row.price.is_finite() || row.price <= 0. || row.timestamp_ms <= 0 {
            return Err(Error::invalid("标记价缺少合约或价格、时间无效"));
        }
        if simulation.is_some() {
            a.mark_pending
                .store(true, std::sync::atomic::Ordering::Release);
            a.maintenance.notify_one();
        }
        if host
            .quotes
            .mark(symbol, row.price, row.timestamp_ms, a.clock.ms())
        {
            a.notify(Topic::Estimate);
        }
        Ok(())
    })
}

unsafe extern "C" fn on_market_trade(ctx: Ptr, row: *const AxMarketTrade) -> i32 {
    let ctx = (&*ctx.cast::<Host>())
        .simulation
        .as_ref()
        .map_or(ctx, |target| target.host.callbacks.ctx);
    deliver(ctx, |_, a| {
        let row = row.as_ref().ok_or_else(|| Error::invalid("缺少逐笔行情"))?;
        let symbol = text(&row.symbol)?;
        let (time, price, quantity) = (row.timestamp_ms, row.price, row.quantity);
        if symbol.is_empty()
            || time <= 0
            || !price.is_finite()
            || price <= 0.
            || !quantity.is_finite()
            || quantity <= 0.
            || row.is_maker > 1
        {
            return Err(Error::invalid("逐笔行情缺少合约或成交价量、时间、方向无效"));
        }
        let maker = row.is_maker == 1;
        if let Some(r) = a.ledger.replay() {
            r.observe(&format!("/market_trade/{symbol}"), |_| {
                Some(json!({
                    "symbol": symbol, "price": price, "quantity": quantity,
                    "source_time_us": time.checked_mul(1000)?, "is_maker": maker
                }))
            });
        }
        if let Some(feed) = a.plugins.feed(symbol) {
            feed.lock().unwrap().trade((time, price, quantity, maker));
        }
        Ok(())
    })
}

unsafe extern "C" fn on_wallet(ctx: Ptr, row: *const AxWalletUpdate) -> i32 {
    deliver(ctx, |_, a| {
        let row = row.as_ref().ok_or_else(|| Error::invalid("缺少钱包增量"))?;
        if row.timestamp_ms <= 0 || row.is_order > 1 {
            return Err(Error::invalid("钱包增量时间或订单标志无效"));
        }
        // The ledger filters stale rows in place. Own the strings before locking it.
        let assets = slice(row.balances, row.balance_count)?;
        let changes = slice(row.positions, row.position_count)?;
        let mut balances = Vec::with_capacity(assets.len());
        for asset in assets {
            balances.push(rows::wallet_balance(asset)?);
        }
        let mut positions = Vec::with_capacity(changes.len());
        for change in changes {
            positions.push(rows::wallet_position(change)?);
        }
        let (updated, _) = a.ledger.apply_report(None, |book, _| {
            let updated = book.wallet_update(
                &mut balances,
                &mut positions,
                row.timestamp_ms,
                row.is_order == 1,
            )?;
            if updated {
                if let Some(r) = a.ledger.replay() {
                    r.capture_wallet(&positions, &balances);
                }
            }
            Ok(updated)
        })?;
        if updated {
            a.balances_changed();
        }
        Ok(())
    })
}

unsafe extern "C" fn event(ctx: Ptr, name: S, data: S) -> i32 {
    if let Some(target) = &(&*ctx.cast::<Host>()).simulation {
        // 撮合会同步回报成交和保存资产，不跨柜台调用持有账户读锁。
        let result = match text(&name) {
            Ok("signal_depth") => {
                decode(&data).and_then(|tick| target.request("signal_depth", &tick, None, None))
            }
            Ok("clear_marks") => {
                target.host.quotes.clear_marks(None);
                return 0;
            }
            Ok("clear_books") => {
                target.host.quotes.clear_books();
                if let Ok(a) = target.account() {
                    a.plugins.disconnect();
                }
                return 0;
            }
            _ => return 0,
        };
        return deliver(target.host.callbacks.ctx, |host, a| {
            for q in result?.quotes {
                host.accept_quote(a, q, QuoteSource::Push)?;
            }
            Ok(())
        });
    }
    if matches!(text(&name), Ok("step")) {
        let h = &*ctx.cast::<Host>();
        return match decode(&data).and_then(|data| {
            let id = data["id"]
                .as_str()
                .ok_or_else(|| Error::invalid("缺少步骤"))?;
            let status = data["status"]
                .as_str()
                .ok_or_else(|| Error::invalid("缺少步骤状态"))?;
            h.step(id, status, &data["details"]);
            Ok(())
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
            "read_only_orders" => host.set_read_only_orders(a, data)?,
            "day_close" => {
                use axile_accounting::{calendar, china_futures};
                let symbol = string("symbol")?;
                let Ok(day) = chrono::NaiveDate::parse_from_str(string("day")?, "%Y%m%d") else {
                    return Ok(());
                };
                if !china_futures::scope(symbol)
                    .is_some_and(|(_, _, windows)| windows[0].0 < china_futures::NIGHT.0)
                {
                    return Ok(());
                }
                let mut prices = host.quotes.lock();
                let mut changed = false;
                for (key, date) in [
                    ("previous", calendar::previous_trading_day(day)),
                    ("close", Some(day)),
                ] {
                    if let (Some(date), Some(price)) =
                        (date, data[key].as_f64().filter(|p| *p > 0.))
                    {
                        changed |= prices.record_close(symbol, date, price);
                    }
                }
                drop(prices);
                if changed {
                    a.notify(Topic::Estimate);
                }
            }
            "market_changed" => {
                // ABI v1 carries no status. Revoke before returning to the
                // broker. Account maintenance checks the new market state.
                a.plugins.disconnect();
                a.notify(Topic::Connection);
                a.notify(Topic::Estimate);
            }
            "trading_day" => a.trading_day(string("day")?.into())?,
            "disconnected" => disconnect(a, string("message")?),
            "uncertain" => {
                a.ledger.invalidate_orders(string("message")?);
                a.session_changed();
            }
            "invalidate" => {
                a.ledger.invalidate_assets(a.ledger.lock());
                a.balances_changed();
            }
            "cancel_rejected" => {
                let symbol = string("symbol")?;
                let order = string("order_id")?;
                let id = data["event_id"]
                    .as_str()
                    .filter(|id| !id.is_empty())
                    .map(String::from)
                    .or_else(|| a.pending_cancel_id(symbol, order))
                    .unwrap_or_else(crate::runtime::id);
                let mut book = a.ledger.lock();
                trace::report(
                    || book.order_leg(&(symbol.into(), order.into())),
                    || {
                        // @trace 收到撤单失败回报
                        trace!();
                    },
                );
                book.record_failure((
                    id,
                    "cancel_order".into(),
                    "rejected".into(),
                    symbol.into(),
                    Some(order.into()),
                    string("message")?.into(),
                    a.clock.now(),
                ));
                drop(book);
                a.activity_changed();
            }
            "clear_marks" => {
                host.quotes.clear_marks(data.as_str());
                a.notify(Topic::Estimate);
            }
            "clear_books" => {
                host.quotes.clear_books();
                a.plugins.disconnect();
                a.plugins.volume_lost(false);
                a.notify(Topic::Connection);
                a.notify(Topic::Estimate);
            }
            "clear_trades" => a.plugins.volume_lost(true),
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
        mark: Some(on_mark),
        market_trade: Some(on_market_trade),
        wallet: Some(on_wallet),
        event: Some(event),
        lookup: Some(lookup),
    }
}

unsafe extern "C" fn lookup(ctx: Ptr, name: S, data: S, reply: *const AxCall) -> i32 {
    let host = &*ctx.cast::<Host>();
    let read = || -> Result<Value> {
        let a = host
            .account
            .read()
            .unwrap()
            .upgrade()
            .ok_or_else(|| Error::unavailable("账户已关闭"))?;
        // 回调也可能来自常驻线程或外部行情线程。首次查合约参数会创建独立行情会话。
        let _runtime = a.runtime.enter();
        let args = decode(&data)?;
        let name = text(&name)?;
        if name == "catalog" {
            let symbols: Vec<String> = serde::Deserialize::deserialize(&args["symbols"])?;
            return Ok(json!(a.resolve(&symbols, "", true)?));
        }
        a.signal_lookup(name, args)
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
