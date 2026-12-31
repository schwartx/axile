//! 每个事件的命令都经过同一份可撤回授权。插件没有账户、柜台或账本的句柄。
use super::{host::Assignment, *};
use crate::runtime::{
    broker::{Broker, Placement},
    conditional::Plan,
    execution::{planning, pricing},
    ledger::snapshot,
    price::validation::{self, Validation},
    quota::charge::Meter,
};
use axile_accounting::{
    assets::Conversion,
    engine::{
        DirectPlan, DirectSpec, OrderPrice, OrderRequest, OrderSide, Rules, Submission, TradingApi,
        TradingLimits,
    },
    execution::BasePosition,
};
use axile_storage::resident::{self as store, Binding};
use serde_json::json;

pub(super) fn side(v: &Value) -> Result<OrderSide> {
    match v.as_str() {
        Some("buy_open") => Ok(OrderSide::BuyOpen),
        Some("sell_open") => Ok(OrderSide::SellOpen),
        Some("buy_close") => Ok(OrderSide::BuyClose),
        Some("sell_close") => Ok(OrderSide::SellClose),
        _ => Err(Error::invalid("自主委托方向或开平无效")),
    }
}

#[derive(Deserialize)]
#[serde(tag = "command", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Command {
    Snapshot,
    Order {
        order_id: String,
    },
    Intent {
        intent: String,
    },
    Submit {
        intent: String,
        side: String,
        quantity: f64,
        price: Option<f64>,
        protection: Option<Plan>,
    },
    Cancel {
        order_id: String,
    },
    ProtectPosition {
        long: bool,
        quantity: f64,
        average: f64,
        plan: Plan,
    },
    CancelProtection {
        group_id: String,
    },
    ConditionalDetail {
        group_id: String,
    },
    Timer {
        key: String,
        due_us: i64,
        expires_us: Option<i64>,
    },
    TradingTimer {
        key: String,
        minutes: u32,
        cutoff_us: i64,
    },
    CancelTimer {
        key: String,
    },
    Checkpoint {
        payload: Value,
    },
    Trace {
        message: String,
    },
    Fail {
        message: String,
    },
}

pub(super) struct Port<'a> {
    pub account: &'a Account,
    pub assignment: &'a Assignment,
    pub binding: &'a Binding,
    pub quote: Option<&'a PriceData>,
    pub permit: Permit,
}

struct Prepared {
    direct: DirectPlan,
    tick: f64,
    instrument: String,
    multiplier: f64,
    conversion: Option<Conversion>,
    unit_cost: f64,
    risk_price: f64,
    band: Option<BasePosition>,
}

impl Port<'_> {
    fn gate(&self) -> Result<std::sync::RwLockReadGuard<'_, ()>> {
        self.account
            .host
            .gate
            .try_read()
            .map_err(|_| Error::busy("常驻交易正在交接"))
    }

    fn check(&self, opening: bool) -> Result<()> {
        let a = self.account;
        let symbol = &self.assignment.symbol;
        a.require_active()?;
        if !a.host.current(self.assignment)
            || !a.residents.owns(&self.permit)
            || a.updates.pending()
            || a.terminating.try_lock().is_err()
        {
            return Err(Error::unavailable("实例正在交接或账户已停止交易"));
        }
        let config = a.config.lock().unwrap();
        if config["is_started"] != true
            || (config["decision"]["mode"] == "strategy") != self.assignment.base.is_none()
        {
            return Err(Error::unavailable("决策实例与账户模式不符"));
        }
        let restricted = |key: &str| {
            config[key].as_array().into_iter().flatten().any(|v| {
                v == symbol
                    || a.uses_catalog()
                        && axile_accounting::engine::futures_scope(symbol).is_some_and(|p| v == &p)
            })
        };
        if restricted("forbidden_symbols") || opening && restricted("risk_symbols") {
            return Err(Error::invalid("合约受到交易限制"));
        }
        drop(config);
        self.permit.check(symbol, opening)
    }

    fn quote(&self, b: &Broker, market: bool) -> Result<PriceData> {
        let a = self.account;
        let symbol = &self.assignment.symbol;
        if !a.conditional_open(symbol)? || !b.state()?.market_available() || !a.ready()? {
            return Err(Error::unavailable("行情连接、交易会话或合约时段不可用"));
        }
        let live = b
            .host
            .quotes
            .get(symbol)
            .ok_or_else(|| Error::unavailable("行情尚未就绪"))?;
        let validation = Validation::new(a);
        for q in [self.quote, Some(&live)].into_iter().flatten() {
            if q.valuation_reference || q.valid_until_us.is_some_and(|t| a.clock.time_us() >= t) {
                return Err(Error::unavailable("常驻报价不可用于下单"));
            }
            if let Some(msg) = validation.error(
                symbol,
                Some(q),
                if market && a.plugin.manifest["daily_limits"] != true {
                    "sizing"
                } else {
                    "order"
                },
            ) {
                return Err(Error::blocked("COMMON.MARKET_DATA.UNAVAILABLE", msg));
            }
        }
        Ok(live)
    }

    fn prepare(
        &self,
        b: &Broker,
        side: OrderSide,
        quantity: f64,
        price: Option<f64>,
    ) -> Result<Prepared> {
        let a = self.account;
        let symbol = &self.assignment.symbol;
        let opening = matches!(side, OrderSide::BuyOpen | OrderSide::SellOpen);
        self.check(opening)?;
        // 已有执行时由 Driver 管理资金刷新，常驻单在此期间仍扣除全部在途占用。
        if opening
            && a.ledger
                .read(|book| book.execution().is_none() && book.needs_cash_refresh())
        {
            if let Ok(_slot) = a.reserve() {
                b.assets(None, false)?;
            }
        }
        let market = price.is_none();
        if market && (a.plugin.id() == "sim" || a.instrument_kind() == "stock" && a.stock_auction())
        {
            return Err(Error::invalid("当前柜台或交易时段不允许市价单"));
        }
        let q = self.quote(b, market)?;
        let mut specs = b.specs(std::slice::from_ref(symbol))?;
        let row = specs.remove(symbol);
        let model = b.state()?.parameter_model;
        let config = a.config.lock().unwrap().clone();
        let rule = pricing::rules(config["trade_rules"].get(symbol), true);
        let cap = pricing::order_cap(&rule["max_single_order_size"])?;
        let header = a
            .ledger
            .read(|book| book.asset_basis(book.execution()).map(|(_, h)| h))?;
        let quotes = pricing::Quotes::from([(symbol.to_owned(), q.clone())]);
        let pricing = pricing::Pricing::new(
            a,
            &header,
            std::iter::once((symbol.as_str(), quantity)),
            &quotes,
        )?;
        if opening && pricing.reduce_only(symbol) {
            return Err(Error::invalid("该合约当前只允许减仓"));
        }
        let priced = pricing.price(
            symbol,
            if opening { quantity } else { 0. },
            &rule,
            row.as_ref(),
            Some(&q),
            Some(q.reference_price()),
            &Value::Null,
        )?;
        let (spec, conversion, tick) = match priced {
            pricing::Price::Ready(spec, c, t) => (spec, c.map(|c| *c), t.or(q.price_tick)),
            pricing::Price::Rejected(row, issue) => {
                return Err(Error::invalid(issue.unwrap_or(row.values.8)))
            }
        };
        let tick = tick
            .filter(|t| t.is_finite() && *t > 0.)
            .ok_or_else(|| Error::invalid("缺少有效最小价位"))?;
        let stock = a.instrument_kind() == "stock";
        let offset = model == "offset";
        let mut rules = Rules {
            offset,
            dual: model == "position_side",
            stock,
            tick: Some(tick),
            step: if stock || offset { Some(1.) } else { spec.4 },
            min_quantity: spec.6,
            min_notional: spec.7.unwrap_or_default(),
            lots: pricing.order_lots(symbol),
            stock_lot: pricing.stock_lot(symbol),
            ..Default::default()
        };
        let policy: Option<crate::futures_close::FuturesClosePolicy> =
            serde_json::from_value(config["futures_close_policy"].clone())?;
        planning::apply_bounds(
            symbol,
            &mut rules,
            row.as_ref(),
            cap,
            &policy.unwrap_or_default(),
        )?;
        if let Some(instrument) = &row {
            let now = a.clock.shanghai();
            if !instrument.current(&now.format("%Y%m%d").to_string())
                || a.plugin.manifest["daily_limits"] == true
                    && instrument.limits_day != crate::runtime::schedule::trading_day(now)?
            {
                return Err(Error::invalid("合约资料或涨跌停价已过期"));
            }
        }
        let band = self.assignment.base.as_ref().map(|base| BasePosition {
            net: base.target,
            opposite: if base.target > 0. {
                base.short
            } else {
                base.long
            },
            max_reduce: self.binding.max_reduce,
        });
        let limits = TradingLimits {
            max_order: self.binding.max_order,
            max_position: band.map_or(self.binding.max_position, |p| {
                p.net.abs() + p.opposite + self.binding.max_add
            }),
        };
        let request = OrderRequest {
            side,
            quantity,
            price: price.map(OrderPrice::Limit).unwrap_or(OrderPrice::Market {
                reference: q.reference_price(),
            }),
        };
        let direct = TradingApi::plan_direct(
            &a.ledger.lock(),
            DirectSpec {
                symbol: symbol.into(),
                rules,
                limits,
            },
            request,
        )
        .map_err(|e| Error::blocked(&e.code, e.message))?;
        let multiplier = spec.3;
        // 柜台未提供实时保证金率时按全额名义价值占用，不用组合杠杆推算。
        let reference = price.unwrap_or_else(|| q.upper_limit_price.max(q.reference_price()));
        let unit_cost = if opening {
            b.opening_cost(
                symbol,
                matches!(side, OrderSide::BuyOpen),
                reference * multiplier,
            )? * conversion.as_ref().map_or(1., |c| c.2)
        } else {
            0.
        };
        direct.check_capacity(&a.ledger.lock(), &self.assignment.owner, unit_cost, band)?;
        Ok(Prepared {
            risk_price: reference,
            direct,
            tick,
            instrument: row.map(|r| r.key()).unwrap_or_default(),
            multiplier,
            conversion,
            unit_cost,
            band,
        })
    }

    fn submit(
        &self,
        b: &Broker,
        intent: String,
        direction: String,
        quantity: f64,
        price: Option<f64>,
        protection: Option<Plan>,
    ) -> Result<Value> {
        if intent.trim().is_empty() || intent.len() > 128 || intent.contains('\0') {
            return Err(Error::invalid("委托需要稳定且不超过 128 字节的请求编号"));
        }
        let side = side(&json!(direction))?;
        let prepared = self.prepare(b, side, quantity, price)?;
        let pieces = &prepared.direct.pieces;
        if let Some(group) = &protection {
            if let Some(base) = &self.assignment.base {
                self.account.ledger.lock().check_increment(
                    &self.assignment.symbol,
                    base.target,
                    0.,
                )?;
            }
            if pieces.iter().any(|s| s.offset != "open") {
                return Err(Error::invalid("仅新开仓可附带保护"));
            }
            if pieces.len() > 1
                && (group.id.len() > 100 || group.rules.iter().any(|r| r.quantity.is_some()))
            {
                return Err(Error::invalid(
                    "拆单保护需要短组编号并且按各笔实际成交数量退出",
                ));
            }
        }
        let mut rows = Vec::new();
        for (i, piece) in pieces.iter().enumerate() {
            let mut group = protection.clone();
            if let Some(g) = group.as_mut().filter(|_| pieces.len() > 1) {
                g.id = format!("{}-{}", g.id, i + 1);
            }
            let key = format!("{intent}:{i}");
            let detail = json!({"side":direction,"quantity":piece.quantity,"price":piece.price,"market":piece.market,
                "offset":piece.offset,"unit_cost":prepared.unit_cost,"plugin":self.assignment.plugin,"base":self.assignment.base,
                "intent":intent,"group_id":group.as_ref().map(|g|&g.id)});
            let response = self.place(b, &prepared, piece, &key, &detail, group);
            match response {
                Ok(id) => rows.push(
                    json!({"order_id":id,"quantity":piece.quantity,"group_id":detail["group_id"]}),
                ),
                Err(mut e) => {
                    e.details["accepted"] = json!(rows);
                    return Err(e);
                }
            }
        }
        Ok(json!({"intent":intent,"orders":rows}))
    }

    fn place(
        &self,
        b: &Broker,
        p: &Prepared,
        sub: &Submission,
        key: &str,
        detail: &Value,
        plan: Option<Plan>,
    ) -> Result<String> {
        let a = self.account;
        let Assignment { owner, symbol, .. } = self.assignment;
        let opening = sub.offset == "open";
        let session = a
            .risk
            .primary()
            .ok_or_else(|| Error::unavailable("额度会话已过期"))?;
        let charge = Meter::new(&session).acquire("place_order", Some(symbol), None, None)?;
        let _gate = self.gate()?;
        self.check(opening)?;
        let (ticket, day) = {
            let mut book = a.ledger.lock();
            let token = p
                .direct
                .reserve(&mut book, sub, owner, p.unit_cost, p.band)?;
            (token, book.current_trading_day().to_owned())
        };
        let intent = store::Intent {
            account: a.account_id,
            owner,
            key,
            day: &day,
            time_us: a.clock.time_us(),
            request: detail,
        };
        if let Err(e) = intent.reserve(&a.path) {
            a.ledger.lock().fail_send(symbol, ticket, true)?;
            return Err(e.into());
        }
        a.host.orders.store(true, Ordering::Release);
        let receipt = |id: Option<&str>, state: &str, reason: Option<&str>| -> Result<()> {
            store::receipt(&a.path, a.account_id, owner, key, id, state, reason)?;
            Ok(())
        };
        let group = match plan
            .map(|g| a.attach(g, owner, owner, symbol, p.tick, sub))
            .transpose()
        {
            Ok(group) => group,
            Err(e) => {
                a.ledger.lock().fail_send(symbol, ticket, true)?;
                receipt(None, "rejected", Some(&e.message))?;
                return Err(e);
            }
        };
        let placement = Placement {
            symbol,
            order: sub,
            ticket,
            instrument: &p.instrument,
            tick: p.tick,
            execution: owner,
            intent: key.into(),
            leg: None,
            parent: None,
            conversion: p.conversion.clone(),
            context: detail.clone(),
        };
        let before = |id: &str| {
            self.check(opening)?;
            a.current()?;
            let live = self.quote(b, sub.market)?;
            if live.price_tick.is_some_and(|v| (v - p.tick).abs() > 1e-9)
                || (!sub.market
                    && a.plugin.manifest["daily_limits"] == true
                    && !validation::price_in_bounds(
                        sub.price,
                        p.tick,
                        live.lower_limit_price,
                        live.upper_limit_price,
                    ))
            {
                return Err(Error::invalid("委托价格已超出涨跌停或交易单位已变化"));
            }
            if sub.market
                && opening
                && live.upper_limit_price.max(live.reference_price()) > p.risk_price + 1e-9
            {
                return Err(Error::unavailable("市价单所需资金已超过原预留"));
            }
            if !id.is_empty() {
                receipt(Some(id), "sending", None)?;
            }
            // 接管按单次意图判定。旧保护已经退出后，常驻实例可以处理新的信号。
            a.authorize_parent(
                &format!("{owner}/{key}"),
                symbol,
                false,
                group.as_deref(),
                id,
                (!opening).then_some(!sub.buy),
                || {
                    let mut book = a.ledger.lock();
                    let _view = b.portfolio_orders(Some(symbol))?;
                    if book.current_trading_day() != day {
                        return Err(Error::unavailable("柜台交易日已切换"));
                    }
                    if let (Some(_), Some(base)) = (&group, &self.assignment.base) {
                        book.check_increment(symbol, base.target, 0.)?;
                    }
                    self.permit.with_authority(symbol, opening, || {
                        book.sending(symbol, ticket, id, Some(p.multiplier))?;
                        Ok(())
                    })
                },
            )
        };
        let result = a.place_order(b, charge, placement, before, |result, unknown| {
            let saved = match &result {
                Ok(id) => receipt(Some(id), "working", None),
                Err(e) => receipt(
                    None,
                    if unknown { "unknown" } else { "rejected" },
                    Some(&e.message),
                ),
            };
            if let Some(group) = &group {
                a.parent_receipt(group, &result, unknown)?;
            }
            saved?;
            result
        });
        a.residents.refresh();
        a.notify(crate::runtime::Topic::Basic);
        result
    }

    fn cancel(&self, b: &Broker, id: String) -> Result<Value> {
        let a = self.account;
        let _gate = self.gate()?;
        let key = (self.assignment.symbol.clone(), id);
        let mut before = || {
            self.check(false)?;
            let book = a.ledger.lock();
            if book.managed_owner(&key) != Some(&self.assignment.owner)
                || book.session.is_terminal(&key)
            {
                return Err(Error::invalid("只能撤销本实例尚未结束的委托"));
            }
            b.check_portfolio_orders(Some(&key.0))
        };
        before()?;
        b.cancel_order(&key, None, None, &mut before)?;
        Ok(json!({"order_id":key.1,"cancel_requested":true}))
    }

    pub(super) fn execute(&self, command: Command) -> Result<Value> {
        let a = self.account;
        let Assignment { owner, symbol, .. } = self.assignment;
        // 恢复和暂停期间仍可核单。只读请求不引导连接，不创建委托，也不赋予发送权限。
        match &command {
            Command::Snapshot | Command::Order { .. } => {
                let book = a.ledger.lock();
                let position = book
                    .reconciled_position(symbol)
                    .ok_or_else(|| Error::unavailable("合约持仓与委托尚未核清"))?;
                if let Command::Order { order_id } = &command {
                    let key = (symbol.clone(), order_id.clone());
                    let order = book
                        .order(&key)
                        .filter(|_| book.managed_owner(&key) == Some(owner))
                        .ok_or_else(|| Error::missing("本实例没有该委托"))?;
                    let fills = book
                        .order_trades(key)
                        .iter()
                        .map(snapshot::trade)
                        .collect::<Vec<_>>();
                    return Ok(
                        json!({"order":snapshot::order(&order, Some(owner.clone())), "fills":fills}),
                    );
                }
                let orders = book
                    .pending(Some(symbol))
                    .iter()
                    .filter(|o| book.managed_owner(&o.key) == Some(owner))
                    .map(|o| snapshot::order(o, Some(owner.clone())))
                    .collect::<Vec<_>>();
                return Ok(
                    json!({"day":book.current_trading_day(),"position":position,"orders":orders}),
                );
            }
            Command::Intent { intent } => {
                let orders = store::history(&a.path, a.account_id, Some((owner, intent)))?;
                return Ok(json!({"intent":intent, "orders":orders}));
            }
            Command::ConditionalDetail { group_id } => {
                return a
                    .conditional_detail(group_id)?
                    .filter(|v| v["execution"] == *owner && v["symbol"] == *symbol)
                    .ok_or_else(|| Error::missing("本实例没有该保护组"));
            }
            _ => (),
        }
        self.check(false)?;
        a.current()?;
        let b = a.require_ready()?;
        a.risk.scoped(a, "resident", || match command {
            Command::Submit {
                intent,
                side,
                quantity,
                price,
                protection,
            } => self.submit(&b, intent, side, quantity, price, protection),
            Command::Cancel { order_id } => self.cancel(&b, order_id),
            Command::ProtectPosition {
                long,
                quantity,
                average,
                plan,
            } => {
                let tick = self
                    .quote(&b, false)?
                    .price_tick
                    .or_else(|| {
                        b.specs(std::slice::from_ref(symbol))
                            .ok()?
                            .get(symbol)
                            .map(|s| s.tick)
                    })
                    .ok_or_else(|| Error::invalid("缺少合约最小价位"))?;
                let _gate = self.gate()?;
                if let Some(base) = &self.assignment.base {
                    a.ledger
                        .lock()
                        .check_increment(symbol, base.target, quantity)?;
                    if long != (base.target > 0.) || a.conditional.symbols().contains(symbol) {
                        return Err(Error::invalid("增强实例只能保护未分配的增量仓位"));
                    }
                }
                let id = plan.id.clone();
                self.check(false)?;
                a.protect_position(owner, symbol, long, quantity, average, tick, plan)?;
                Ok(json!({"group_id":id}))
            }
            Command::CancelProtection { group_id } => {
                let _gate = self.gate()?;
                self.check(false)?;
                a.cancel_protection(owner, &group_id)?;
                Ok(json!({"group_id":group_id}))
            }
            _ => Err(Error::invalid("不是交易指令")),
        })
    }
}
