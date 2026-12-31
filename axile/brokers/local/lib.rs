//! 本地同步撮合。先持久化再发布成交。
use axile_broker_abi::trace::emit as trace_sink;
axile_broker_abi::install_trace!();
mod quotes;
mod settlement;
mod trace;
mod tushare;

use anyhow::{anyhow, bail, ensure, Context, Result};
use axile_broker_abi::*;
use chrono::DateTime;
use serde_json::{json, Value};
use std::{ffi::c_void, sync::Mutex};
use uuid::Uuid;

type Ptr = *mut c_void;
use AxStr as S;

struct Local {
    host: AxHost,
    config: Value,
    mark: String,
    market: String,
    book: Mutex<Book>,
}

#[derive(Default)]
struct Book {
    contracts: Value,
    assets: Value,
    quotes: Value,
    securities: Value,
    records: Vec<std::sync::Arc<Record>>,
}

#[derive(Clone, Default)]
struct Fill {
    volume: f64,
    price: f64,
    fee: f64,
    realized_pnl: Option<f64>,
    unit: f64,
    opening: bool,
    rejection: String,
}

#[derive(Clone)]
struct Trade {
    id: String,
    time: String,
    fill: Fill,
}

#[derive(Clone)]
struct Record {
    trace_owner: AxTraceContext,
    cancel_time: Option<String>,
    pending: bool,
    trades: Vec<Trade>,
    id: String,
    symbol: String,
    direction: String,
    kind: String,
    side: String,
    volume: f64,
    price: f64,
    time: String,
    currency: String,
    fill: Fill,
}

impl Record {
    fn apply(&mut self, fill: Fill, time: String, streaming: bool) {
        if fill.volume > 0. {
            let total = self.fill.volume + fill.volume;
            self.fill.price += (fill.price - self.fill.price) * (fill.volume / total);
            self.fill.volume = if (self.volume - total).abs() <= self.volume * 1e-12 {
                self.volume
            } else {
                total
            };
            self.fill.opening = fill.opening;
            self.trades.push(Trade {
                id: Uuid::new_v4().simple().to_string(),
                time,
                fill,
            });
        } else {
            self.fill.rejection = fill.rejection;
        }
        self.pending = streaming
            && self.kind == "LIMIT"
            && self.fill.rejection.is_empty()
            && self.fill.volume < self.volume;
    }

    fn order(&self) -> AxOrder {
        let f = &self.fill;
        let status = if !f.rejection.is_empty() && f.volume == 0. {
            "REJECTED"
        } else if f.volume == self.volume {
            "FILLED"
        } else if self.pending {
            if f.volume > 0. {
                "PARTIALLY_FILLED"
            } else {
                "PENDING"
            }
        } else {
            "CANCELED"
        };
        let offset = if f.volume == 0. {
            ""
        } else if f.opening {
            "OPEN"
        } else {
            "CLOSE"
        };
        AxOrder {
            symbol: S::borrow(&self.symbol),
            order_id: S::borrow(&self.id),
            direction: S::borrow(&self.direction),
            order_type: S::borrow(&self.kind),
            volume: self.volume,
            price: self.price,
            filled_volume: f.volume,
            avg_price: f.price,
            status: S::borrow(status),
            offset: S::borrow(offset),
            position_side: S::borrow(&self.side),
            create_time: S::borrow(&self.time),
            update_time: S::borrow(
                self.cancel_time
                    .as_ref()
                    .unwrap_or_else(|| self.trades.last().map_or(&self.time, |t| &t.time)),
            ),
            message: S::borrow(&f.rejection),
            ..Default::default()
        }
    }

    fn emit(&self, c: &AxCall, host: Option<&AxHost>) -> Result<()> {
        let order = self.order();
        unsafe {
            let start = if host.is_some() {
                self.trades.len().saturating_sub(1)
            } else {
                0
            };
            for t in &self.trades[start..] {
                let trade = AxTrade {
                    symbol: order.symbol,
                    order_id: order.order_id,
                    trade_id: S::borrow(&t.id),
                    direction: order.direction,
                    offset: S::borrow(if t.fill.opening { "OPEN" } else { "CLOSE" }),
                    trade_time: S::borrow(&t.time),
                    volume: t.fill.volume,
                    price: t.fill.price,
                    position_side: order.position_side,
                    commission_asset: S::borrow(&self.currency),
                    commission: t.fill.fee,
                    has_commission: 1,
                    realized_pnl: t.fill.realized_pnl.unwrap_or_default(),
                    has_realized_pnl: t.fill.realized_pnl.is_some().into(),
                    unit: t.fill.unit,
                    ..Default::default()
                };
                if let Some(host) = host {
                    ensure!(
                        host.trade.unwrap()(host.ctx, &trade, &order) == 0,
                        "成交回报失败"
                    );
                } else {
                    c.trades.unwrap()(c.ctx, &trade, 1);
                }
            }
        }
        Ok(())
    }
}

fn invoke(c: &AxCall, f: impl FnOnce() -> Result<()>) -> i32 {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f))
        .unwrap_or_else(|_| Err(anyhow!("本地撮合异常")))
    {
        Ok(()) => 0,
        Err(e) => {
            let error = json!({"message":e.to_string()}).to_string();
            unsafe { c.error.unwrap()(c.ctx, S::borrow(&error)) };
            -1
        }
    }
}

fn meter(c: &AxCall, name: &str) -> Result<()> {
    ensure!(
        unsafe { c.meter.unwrap()(c.ctx, S::borrow(name), S::default()) } == 0,
        "查询未获授权"
    );
    Ok(())
}

fn reply(c: &AxCall, value: Value) {
    unsafe { c.result.unwrap()(c.ctx, S::borrow(&value.to_string())) }
}

impl Local {
    fn streaming(&self) -> bool {
        self.config["quote_source"]["kind"] == "broker"
    }

    fn depth(&self, book: &mut Book, tick: &Value, c: &AxCall) -> Result<()> {
        let symbol = tick["symbol"].as_str().context("盘口缺少标的")?;
        let id = tick["depth_id"].as_i64().context("缺少盘口编号")?;
        let q = &mut book.quotes[symbol];
        if q["depth_id"].as_i64().is_some_and(|previous| id < previous) {
            return Ok(());
        }
        let pending: Vec<_> = book
            .records
            .iter()
            .enumerate()
            .filter(|(_, r)| r.pending && r.symbol == symbol)
            .map(|(i, _)| i)
            .collect();
        if !pending.is_empty() {
            ensure!(
                q.is_object() && book.contracts[symbol].is_object(),
                "{symbol} 挂单缺少行情或合约规则"
            );
        }
        // 空仓策略可以先收盘口。单帧深度不能替代首次报单时查询的完整估值快照。
        if q.is_object() {
            for key in ["bids", "asks", "depth_id"] {
                q[key] = tick[key].clone();
            }
        }
        for i in pending {
            let row = book.records[i].clone();
            // 行情线程可依次撮合多笔挂单。仅在本轮结算中恢复各自的下单归属。
            let (fill, forced) = axile_broker_abi::trace::resume(row.trace_owner, || {
                let matched = self.match_order(book, &row)?;
                self.settle(book, matched)
            })?;
            drop(row);
            if fill.volume == 0. && fill.rejection.is_empty() {
                continue;
            }
            let traded = fill.volume > 0.;
            book.records.extend(forced.iter().cloned());
            let row = std::sync::Arc::make_mut(&mut book.records[i]);
            row.apply(fill, self.now()?.to_rfc3339(), forced.is_empty());
            if traded {
                row.emit(c, Some(&self.host))?;
            } else {
                ensure!(
                    unsafe { self.host.order.unwrap()(self.host.ctx, &row.order()) } == 0,
                    "委托回报失败"
                );
            }
            for close in forced {
                close.emit(c, Some(&self.host))?;
            }
        }
        quotes::emit(tick, c)
    }

    fn stock(&self) -> bool {
        self.market == "cn_stock"
    }

    fn lookup(&self, name: &str, args: &Value) -> Result<Value> {
        let (rc, row) = json_reply(|c| unsafe {
            self.host.lookup.unwrap()(
                self.host.ctx,
                S::borrow(name),
                S::borrow(&args.to_string()),
                c,
            )
        });
        let data: Value = serde_json::from_str(&row)?;
        ensure!(
            rc == 0,
            "{}",
            data["message"].as_str().unwrap_or("账户资料读取失败")
        );
        Ok(data)
    }

    fn restore(&mut self) -> Result<()> {
        let mut assets = self.lookup("signal_restore", &Value::Null)?;
        if assets.is_null() {
            assets = self.config["manual_assets"].clone();
            ensure!(assets.is_object(), "请配置期初资产");
            assets["source"] = json!("signal_opening");
        }
        if assets["positions"].is_null() {
            assets["positions"] = json!([]);
        }
        ensure!(
            assets["positions"].is_array()
                && assets["available_cash"].is_number()
                && assets["total_asset"].is_number(),
            "账户资产无效"
        );
        if self.stock() || self.market == "cn_futures" {
            ensure!(
                assets["currency"]
                    .as_str()
                    .is_some_and(|s| s.trim().eq_ignore_ascii_case("CNY")),
                "A 股和国内期货模拟账户需要以 CNY 计价"
            );
        }
        self.book.get_mut().unwrap().assets = assets;
        Ok(())
    }

    fn now(&self) -> Result<DateTime<chrono::Utc>> {
        DateTime::from_timestamp_millis(unsafe { self.host.now_ms.unwrap()(self.host.ctx) })
            .context("账户时间无效")
    }

    fn save(&self, book: &mut Book, mut assets: Value) -> Result<()> {
        assets["update_time"] = json!(self.now()?.to_rfc3339());
        assets["source"] = json!("signal_follow");
        self.lookup("signal_save", &assets)?;
        book.assets = assets;
        Ok(())
    }

    fn query(&self, op: &str, args: &Value, c: &AxCall) -> Result<()> {
        if op == "state" {
            reply(
                c,
                json!({"connected":!self.market.is_empty(),"revision":0,"recovering":false,
                "market_status":null,"account_mark":self.mark,"split_positions":!self.stock(),
                "parameter_model":if self.stock() {"directional"} else {"position_side"}}),
            );
            return Ok(());
        }
        let mut book = self.book.lock().unwrap();
        match op {
            "market_connect" => {}
            "subscribe" if self.market.is_empty() => {
                let symbols: Vec<String> = serde_json::from_value(args["symbols"].clone())?;
                let rows = tushare::read(&self.config, &symbols)?;
                for key in symbols {
                    if let Some(row) = rows.get(&key) {
                        quotes::emit(row, c)?;
                    }
                }
            }
            "checkpoint" if self.streaming() => {
                if !book.assets["contract_state"].is_null() {
                    let assets = book.assets.clone();
                    self.save(&mut book, assets)?;
                }
            }
            "held" => reply(
                c,
                json!(book.positions().map(|p| &p["symbol"]).collect::<Vec<_>>()),
            ),
            "assets" => {
                if args["background"] != true {
                    meter(c, "query_account")?;
                }
                self.assets(&mut book, args, c)?;
            }
            "quotes" | "planning_quotes" | "subscribe" => {
                let symbols: Vec<String> = serde_json::from_value(args["symbols"].clone())?;
                if !symbols.is_empty() {
                    meter(c, "query_depth_market_data")?;
                    if op == "planning_quotes" {
                        let missing: Vec<_> = symbols
                            .iter()
                            .filter(|s| book.quotes[*s].is_null())
                            .cloned()
                            .collect();
                        self.fetch(&mut book, &missing)?;
                    } else {
                        self.fetch(&mut book, &symbols)?;
                    }
                    for s in symbols {
                        quotes::emit(&book.quotes[&s], c)?;
                    }
                }
            }
            "stock_budget" if self.stock() => {
                self.check_stock_budget(&book, serde_json::from_value(args.clone())?)?;
                reply(c, json!(true));
            }
            "instrument_rules" => reply(
                c,
                self.rules(&mut book, serde_json::from_value(args.clone())?)?,
            ),
            "signal_depth" => self.depth(&mut book, args, c)?,
            "open_orders" | "order" | "recent_orders" | "order_trades" | "recent_trades" => {
                for row in &book.records {
                    if (op == "open_orders" && !row.pending)
                        || args["symbol"].as_str().is_some_and(|s| s != row.symbol)
                        || args["order_id"].as_str().is_some_and(|id| id != row.id)
                    {
                        continue;
                    }
                    if op.ends_with("trades") {
                        row.emit(c, None)?;
                    } else {
                        unsafe { c.orders.unwrap()(c.ctx, &row.order(), 1) }
                    }
                }
            }
            _ => bail!("本地柜台不支持 {op}"),
        }
        Ok(())
    }
}

unsafe extern "C" fn create(host: *const AxHost, config: S, call: *const AxCall) -> Ptr {
    let mut handle = std::ptr::null_mut();
    invoke(&*call, || {
        let mut spec: Value = serde_json::from_str(config.text().map_err(|e| anyhow!(e))?)?;
        let (market, mark) = if spec["market_only"] == true {
            (String::new(), String::new())
        } else {
            let id = spec["account_id"]
                .as_i64()
                .context("本地柜台需要绑定账户")?;
            let market = spec["market"].as_str().context("缺少模拟市场")?.to_owned();
            (market, format!("本地模拟 {id}"))
        };
        let mut local = Local {
            host: *host,
            config: spec["account_config"].take(),
            market,
            mark,
            book: Mutex::default(),
        };
        if !local.market.is_empty() {
            local.restore()?;
        }
        handle = Box::into_raw(Box::new(local)).cast();
        Ok(())
    });
    handle
}

unsafe extern "C" fn destroy(ptr: Ptr) {
    drop(Box::from_raw(ptr.cast::<Local>()));
}

unsafe extern "C" fn request(ptr: Ptr, name: S, args: S, call: *const AxCall) -> i32 {
    let c = &*call;
    invoke(c, || {
        let op = name.text().map_err(|e| anyhow!(e))?;
        let args = serde_json::from_str(args.text().map_err(|e| anyhow!(e))?)?;
        (&*ptr.cast::<Local>()).query(op, &args, c)
    })
}

unsafe extern "C" fn send_order(ptr: Ptr, r: *const AxOrderRequest, call: *const AxCall) -> i32 {
    let (local, r, c) = (&*ptr.cast::<Local>(), &*r, &*call);
    invoke(c, || {
        ensure!(!local.market.is_empty(), "独立行情实例不能提交模拟委托");
        let mut book = local.book.lock().unwrap();
        let symbol = r.symbol.text().map_err(|e| anyhow!(e))?;
        let side = r.position_side.text().map_err(|e| anyhow!(e))?;
        let direction = r.direction.text().map_err(|e| anyhow!(e))?;
        let kind = r.order_type.text().map_err(|e| anyhow!(e))?;
        ensure!(
            matches!(direction, "BUY" | "SELL")
                && matches!(kind, "LIMIT" | "MARKET")
                && r.volume.is_finite()
                && r.volume > 0.,
            "委托参数无效"
        );
        ensure!(
            !book.quotes[symbol].is_null()
                && book
                    .positions()
                    .all(|p| !book.quotes[p["symbol"].as_str().unwrap_or_default()].is_null()),
            "模拟委托缺少已准备的行情"
        );
        let now = local.now()?;
        let q = &book.quotes[symbol];
        ensure!(
            !q["valid_until_us"]
                .as_i64()
                .is_some_and(|until| until < now.timestamp_micros()),
            "模拟行情已过期"
        );
        ensure!(
            kind == "MARKET" || (r.price.is_finite() && r.price > 0.),
            "委托价格无效"
        );
        let mut row = Record {
            trace_owner: axile_broker_abi::trace::capture(),
            id: Uuid::new_v4().simple().to_string(),
            symbol: symbol.into(),
            direction: direction.into(),
            kind: kind.into(),
            side: side.to_ascii_uppercase(),
            volume: r.volume,
            price: r.price,
            time: now.to_rfc3339(),
            currency: book.assets["currency"].as_str().unwrap_or_default().into(),
            cancel_time: None,
            pending: false,
            trades: vec![],
            fill: Fill::default(),
        };
        let matched = local.match_order(&mut book, &row)?;
        ensure!(
            c.authorize.unwrap()(c.ctx, S::borrow(&row.id)) == 0,
            "委托未获授权"
        );
        let (fill, forced) = local.settle(&mut book, matched)?;
        row.apply(
            fill,
            now.to_rfc3339(),
            local.streaming() && forced.is_empty(),
        );
        let row = std::sync::Arc::new(row);
        book.records.push(row.clone());
        book.records.extend(forced.iter().cloned());
        row.emit(c, Some(&local.host))?;
        for close in forced {
            close.emit(c, Some(&local.host))?;
        }
        c.receipt.unwrap()(c.ctx, &row.order());
        Ok(())
    })
}

unsafe extern "C" fn send_cancel(ptr: Ptr, r: *const AxCancelRequest, call: *const AxCall) -> i32 {
    let (local, r, c) = (&*ptr.cast::<Local>(), &*r, &*call);
    invoke(c, || {
        let id = r.order_id.text().map_err(|e| anyhow!(e))?;
        let symbol = r.symbol.text().map_err(|e| anyhow!(e))?;
        let mut book = local.book.lock().unwrap();
        let row = book
            .records
            .iter_mut()
            .find(|r| r.id == id && r.symbol == symbol)
            .context("未找到模拟委托")?;
        ensure!(
            c.authorize.unwrap()(c.ctx, S::default()) == 0,
            "撤单未获授权"
        );
        if row.pending {
            let row = std::sync::Arc::make_mut(row);
            row.pending = false;
            row.cancel_time = Some(local.now()?.to_rfc3339());
        }
        c.receipt.unwrap()(c.ctx, &row.order());
        Ok(())
    })
}

#[no_mangle]
pub extern "C" fn axile_broker_init() -> *const AxBrokerApi {
    static API: AxBrokerApi = AxBrokerApi {
        abi_version: AX_BROKER_ABI,
        struct_size: std::mem::size_of::<AxBrokerApi>() as u32,
        host_size: std::mem::size_of::<AxHost>() as u32,
        mark_size: std::mem::size_of::<AxMark>() as u32,
        market_trade_size: std::mem::size_of::<AxMarketTrade>() as u32,
        wallet_update_size: std::mem::size_of::<AxWalletUpdate>() as u32,
        wallet_balance_size: std::mem::size_of::<AxWalletBalance>() as u32,
        wallet_position_size: std::mem::size_of::<AxWalletPosition>() as u32,
        order_size: std::mem::size_of::<AxOrder>() as u32,
        trade_size: std::mem::size_of::<AxTrade>() as u32,
        cancel_size: std::mem::size_of::<AxCancelRequest>() as u32,
        identity_size: std::mem::size_of::<AxIdentity>() as u32,
        identity_field_size: std::mem::size_of::<AxIdentityField>() as u32,
        create: Some(create),
        destroy: Some(destroy),
        request: Some(request),
        send_order: Some(send_order),
        send_cancel: Some(send_cancel),
    };
    &API
}
