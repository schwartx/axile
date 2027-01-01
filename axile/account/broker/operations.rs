use super::*;
use crate::runtime::quota::session::Scope;
use crate::runtime::{
    execution::pricing::{self, Price},
    pb,
    price::PriceData,
};
use axile_accounting::assets::Header;
use axile_accounting::{activity::normalize_fill, resident::Key, OrderGap};
use std::collections::{BTreeMap, HashMap, HashSet};

type Prices = (Vec<pricing::PricedTarget>, HashMap<String, Value>);

impl ReadOnlyOrders {
    /// 组合查询只支持标准委托，不能把未建模的委托解释为空。
    pub(in crate::runtime) fn check(&self, symbol: Option<&str>) -> Result<()> {
        if let Some(message) = &self.error {
            return Err(Error::unavailable(message.clone()));
        }
        if self
            .rows
            .iter()
            .any(|row| symbol.is_none_or(|s| s == row.symbol))
        {
            return Err(Error::unavailable(
                "查询范围包含只读委托，请在账户在途委托中核对",
            ));
        }
        Ok(())
    }
}

impl Broker {
    pub(in crate::runtime) fn settled_holdings(
        &self,
        book: &axile_accounting::resident::Resident,
        symbol: &str,
    ) -> Option<(f64, f64)> {
        let (_, long, short, ..) = book.reconciled_position(symbol)?;
        if book.session.has_active(symbol)
            || book.awaiting_receipt(symbol)
            || self.check_portfolio_orders(Some(symbol)).is_err()
        {
            return None;
        }
        Some((long, short))
    }

    pub fn check_portfolio_orders(&self, symbol: Option<&str>) -> Result<()> {
        self.portfolio_orders(symbol).map(drop)
    }

    // 临发时按账本、只读委托的顺序加锁，与常驻恢复相同。
    pub(in crate::runtime) fn portfolio_orders(
        &self,
        symbol: Option<&str>,
    ) -> Result<std::sync::MutexGuard<'_, ReadOnlyOrders>> {
        let view = self.host.read_only_orders.lock().unwrap();
        view.check(symbol)?;
        Ok(view)
    }

    pub fn specs(&self, keys: &[String]) -> Result<crate::instrument::Rows> {
        let a = self.account()?;
        if !a.uses_catalog() || keys.is_empty() {
            return Ok(Default::default());
        }
        let day = if a.plugin.manifest["daily_limits"] == true {
            a.ledger.lock().current_trading_day().to_owned()
        } else {
            String::new()
        };
        let rows = a.resolve(keys, &day, false)?;
        keys.iter()
            .map(|key| {
                let row = pb::Instrument::lookup(&rows, key)
                    .map_err(Error::invalid)?
                    .ok_or_else(|| Error::invalid(format!("缺少合约规格 {key}")))?;
                Ok((key.clone(), row.clone()))
            })
            .collect()
    }

    pub fn quotes(
        &self,
        symbols: &[&str],
        purpose: QuoteUse,
    ) -> Result<HashMap<String, PriceData>> {
        let keys = symbols.iter().map(|&s| s.to_owned()).collect::<Vec<_>>();
        self.request_quotes(symbols, purpose, &self.specs(&keys)?)
    }

    pub fn request_quotes(
        &self,
        symbols: &[&str],
        purpose: QuoteUse,
        specs: &crate::instrument::Rows,
    ) -> Result<pricing::Quotes> {
        if symbols.is_empty() && matches!(purpose, QuoteUse::Snapshot | QuoteUse::Planning) {
            return Ok(HashMap::new());
        }
        let mut contracts = json!({});
        for &symbol in symbols {
            if let Some(row) = specs.get(symbol) {
                contracts[symbol] =
                    json!({"exchange":row.exchange,"tick":row.tick,"multiplier":row.multiplier});
            }
        }
        let mut args = json!({"symbols":symbols,"contracts":contracts});
        let operation = match purpose {
            QuoteUse::Planning => "planning_quotes",
            QuoteUse::Snapshot => "quotes",
            QuoteUse::Execution => "subscribe",
            QuoteUse::Valuation => {
                args["valuation"] = Value::Bool(true);
                "subscribe"
            }
        };
        let out = self.query(operation, args)?;
        let a = self.account()?;
        let mut result = HashMap::new();
        for q in out.quotes {
            if let Some(q) = self.host.accept_quote(&a, q, QuoteSource::Query)? {
                result.insert(q.row.0.clone(), q);
            }
        }
        Ok(result)
    }

    pub fn reference_quote(&self, symbol: &str) -> Result<PriceData> {
        let cached = self.host.quotes.last(symbol);
        let mut quote = match cached.filter(|q| q.row.1 > 0.) {
            Some(q) => q,
            None => self
                .quotes(&[symbol], QuoteUse::Snapshot)?
                .remove(symbol)
                .filter(|q| q.row.1 > 0.)
                .ok_or_else(|| Error::invalid(format!("{symbol} 缺少参考行情")))?,
        };
        quote.valuation_reference = true;
        Ok(quote)
    }

    // Capture the watermark after waiting for quota. A response may arrive
    // behind a newer unsolicited report and must never roll it back.
    fn read(
        &self,
        name: &'static str,
        symbol: Option<&str>,
        order: Option<&str>,
        ticket: Option<u64>,
    ) -> Result<(Response, u64)> {
        let a = self.account()?;
        let op = if name.ends_with("trades") {
            "query_trades"
        } else {
            "query_order"
        };
        with_session(&a, false, |s| {
            let charge = Meter::new(s).acquire(op, symbol, order, ticket)?;
            let watermark = a.ledger.lock().order_version();
            let r = self.request(
                name,
                &json!({"symbol":symbol,"order_id":order}),
                Some(s),
                None,
            );
            charge.finish(r.as_ref().err(), None)?;
            Ok((r?, watermark))
        })
    }

    pub fn refresh_orders(&self, symbol: Option<&str>, ticket: Option<u64>) -> Result<()> {
        let a = self.account()?;
        let (r, watermark) = self.read("open_orders", symbol, None, ticket)?;
        a.apply_orders(None, |book, _| {
            let snapshot = a.ledger.replay().map(|replay| {
                let keys: Vec<_> = r.orders.iter().map(|row| row.key.clone()).collect();
                (replay, keys)
            });
            for row in &r.orders {
                events::check_day(book, &row.info.trading_day)?;
            }
            let (accepted, missing) =
                book.reconcile_orders(r.orders, watermark, false, symbol, a.clock.now())?;
            if let Some((replay, keys)) = snapshot {
                for i in accepted {
                    replay.capture_order(book, &keys[i], None, "report");
                }
                replay.capture_invalidated(&missing);
            }
            Ok(())
        })
    }

    pub fn reconcile_order(&self, key: &Key, ticket: Option<u64>) -> Result<()> {
        let a = self.account()?;
        let (mut r, watermark) = self.read("order", Some(&key.0), Some(&key.1), ticket)?;
        let Some(row) = r.orders.pop() else {
            return Ok(());
        };
        if !r.orders.is_empty() || row.key != *key {
            return Err(Error::invalid("委托查询返回的身份不匹配"));
        }
        events::accept_order(&a, row, Some(watermark))
    }

    // 已落库的委托可能已从在途列表消失。逐单补齐回报与成交，合约级失败不阻断其他合约。
    pub(in crate::runtime) fn reconcile_orders(
        &self,
        a: &Account,
        keys: impl IntoIterator<Item = Key>,
    ) -> Result<BTreeMap<String, String>> {
        let mut failed = BTreeMap::new();
        for key in keys {
            // 等待查询槽期间回报可能已经到达。与 Driver 一样，缺委托回报时先查委托。
            let fills_only = {
                let b = a.ledger.lock();
                let status = b.session.present(&key).map(|o| (o.terminal(), o.gap()));
                match status {
                    Some((true, None)) if b.account.order_ready(&key) => continue,
                    Some((true, None)) | Some((_, Some(OrderGap::Trades))) => true,
                    Some((_, Some(OrderGap::Report))) | Some((false, None)) | None => false,
                }
            };
            let repair = || {
                if !fills_only {
                    self.reconcile_order(&key, None)?;
                }
                self.repair_order_trades(&key, None)?;
                if a.ledger.read(|book| book.session.present(&key).is_none()) {
                    return Err(Error::unavailable("未找到关联委托，禁止重发"));
                }
                Ok(())
            };
            if let Err(e) = repair() {
                if e.interrupts_recovery() {
                    return Err(e);
                }
                // @trace 关联委托与成交尚未核清
                trace!(symbol = key.0, order = key.1, e.message);
                failed
                    .entry(key.0)
                    .or_insert_with(|| format!("等待核对委托 {} · {}", key.1, e.message));
            }
        }
        Ok(failed)
    }

    fn identify(&self, fills: &mut [Fill], symbol: Option<&str>) -> Result<()> {
        let a = self.account()?;
        if a.plugin.manifest["settlement_queries"] != true {
            return Ok(());
        }
        for fill in fills.iter_mut() {
            normalize_fill(&mut fill.row);
        }
        let missing = {
            let book = a.ledger.lock();
            fills
                .iter()
                .any(|fill| book.trade_order(&fill.row).is_none())
        };
        if missing {
            let orders = self.recent_orders(symbol)?.orders;
            a.apply_orders(None, |book, _| {
                for o in orders {
                    events::check_day(book, &o.info.trading_day)?;
                    book.session.associate_order(&o.key, &o.info)?;
                }
                book.settle_trades();
                Ok(())
            })?;
        }
        let book = a.ledger.lock();
        for Fill { row, .. } in fills {
            row.1 .0 = book
                .trade_order(row)
                .ok_or_else(|| Error::invalid("成交缺少唯一可验证的委托关联"))?;
        }
        Ok(())
    }

    fn order_fills(&self, key: &Key, ticket: Option<u64>) -> Result<Vec<Fill>> {
        let (response, _) = self.read("order_trades", Some(&key.0), Some(&key.1), ticket)?;
        let mut fills = response.trades.unwrap_or_default();
        self.identify(&mut fills, Some(&key.0))?;
        fills.retain(|f| f.row.0 .0 == key.0 && f.row.1 .0 == key.1);
        Ok(fills)
    }

    pub fn order_trades(&self, key: &Key) -> Result<Vec<TradeRow>> {
        Ok(self
            .order_fills(key, None)?
            .into_iter()
            .map(|f| f.row)
            .collect())
    }

    /// CTP 的 signal_rates 已叠加相对费率和交易所基准，同一连接、交易日内按合约复用。
    pub(in crate::runtime) fn opening_cost(
        &self,
        symbol: &str,
        buy: bool,
        nominal: f64,
    ) -> Result<f64> {
        let account = self.account()?;
        if account.plugin.manifest["settlement_queries"] != true {
            return Ok(nominal);
        }
        let revision = self.state()?.revision;
        let day = account.ledger.lock().current_trading_day().to_owned();
        let cached = self
            .opening_rates
            .lock()
            .unwrap()
            .get(symbol)
            .filter(|(rev, d, _)| *rev == revision && *d == day)
            .map(|(_, _, rates)| rates.clone());
        let rates = if let Some(r) = cached {
            r
        } else {
            let r: pb::Rates = serde_json::from_value(self.rates("signal_rates", symbol)?)?;
            if self.state()?.revision != revision
                || account.ledger.lock().current_trading_day() != day
            {
                return Err(Error::unavailable("查询保证金率时柜台会话已切换"));
            }
            self.opening_rates
                .lock()
                .unwrap()
                .insert(symbol.into(), (revision, day, r.clone()));
            r
        };
        let (ratio, fixed) = if buy {
            (rates.long_ratio, rates.long_per_lot)
        } else {
            (rates.short_ratio, rates.short_per_lot)
        };
        let margin = nominal * ratio.unwrap_or(0.) + fixed.unwrap_or(0.);
        let fee = nominal * rates.open_ratio.unwrap_or(0.) + rates.open_per_lot.unwrap_or(0.);
        if rates.is_relative == Some(true)
            || !margin.is_finite()
            || !fee.is_finite()
            || margin <= 0.
            || fee < 0.
        {
            return Err(Error::unavailable("无法确认合约实际保证金或开仓费率"));
        }
        Ok(margin + fee)
    }

    pub fn rates(&self, name: &'static str, symbol: &str) -> Result<Value> {
        let spec = self
            .specs(&[symbol.into()])?
            .remove(symbol)
            .ok_or_else(|| Error::invalid("缺少合约规格"))?;
        Ok(self
            .query(name, json!({"symbol":spec.symbol,"exchange":spec.exchange}))?
            .value)
    }
    pub fn repair_order_trades(&self, key: &Key, ticket: Option<u64>) -> Result<()> {
        let a = self.account()?;
        for fill in self.order_fills(key, ticket)? {
            events::accept_trade(&a, fill, None)?;
        }
        Ok(())
    }

    pub fn repair_trades(&self) -> Result<Vec<Value>> {
        let a = self.account()?;
        let fills = self.recent_trade_rows(None, &Value::Null)?;
        let keys = fills
            .iter()
            .map(|r| r.row.0 .0.clone())
            .collect::<HashSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        let specs = self.specs(&keys)?;
        let day = a.ledger.lock().current_trading_day().to_owned();
        let mut seen = HashSet::new();
        let mut result = Vec::new();
        for ((symbol, date, exchange, id), (_, time, volume, price, _), info) in
            fills.into_iter().map(|f| f.row)
        {
            if day != date || date.is_empty() || exchange.is_empty() {
                return Err(Error::invalid("柜台成交信息不完整，无法补录"));
            }
            let key = format!("{exchange}:{date}:{symbol}:{id}");
            if seen.insert(key.clone()) {
                result.push(json!({"key":key,"time":time,"symbol":symbol,"exchange":exchange,
                    "direction":info.direction,"offset":info.offset_flag,"hedge":info.hedge_flag,
                    "order_sys_id":info.order_sys_id,"volume":volume,"price":price,"multiplier":specs[&symbol].multiplier}));
            }
        }
        Ok(result)
    }

    pub fn cancel_order(
        &self,
        key: &Key,
        manual_event: Option<&str>,
        ticket: Option<u64>,
        before: &mut (dyn FnMut() -> Result<()> + Send),
    ) -> Result<()> {
        self.cancel_metered(key, manual_event, before, |s| {
            Meter::new(s).acquire("cancel_order", Some(&key.0), Some(&key.1), ticket)
        })
    }

    pub(in crate::runtime) fn cancel_metered(
        &self,
        key: &Key,
        manual_event: Option<&str>,
        before: &mut (dyn FnMut() -> Result<()> + Send),
        acquire: impl FnOnce(&Session) -> Result<Charge>,
    ) -> Result<()> {
        let a = self.account()?;
        let book = &a.ledger;
        let event = manual_event.map_or_else(crate::runtime::id, str::to_owned);
        let mut pending = None;
        let mut authorized = false;
        let mut result = with_session(&a, false, |s| {
            let scope = s.scope();
            if matches!(scope, Scope::Conditional) && book.lock().session.cancel_sent(key) {
                // 接管前原算法已经撤过。保护组已持久化撤单意图，后续只查终态和成交。
                return Ok(());
            }
            let charge = acquire(s)?;
            let identity = book
                .lock()
                .session
                .get(key)
                .and_then(|o| o.info.native_identity.clone());
            let fields = identity.as_ref().map(AxIdentity::fields);
            let r = AxCancelRequest {
                symbol: S::borrow(&key.0),
                order_id: S::borrow(&key.1),
                event_id: S::borrow(&event),
                identity: AxIdentity::borrow(fields.as_deref()),
            };
            let mut send = || {
                let receipt = self.cancel(s, &r, &mut |_| {
                    before()?;
                    if a.market_schedule == axile_accounting::market::MarketSchedule::CnStock
                        && !a.stock_cancel_allowed()
                    {
                        return Err(Error::blocked(
                            "COMMON.CANCEL.RESTRICTED",
                            "当前股票交易阶段不允许撤单，保留原委托并继续核实终态",
                        ));
                    }
                    // 额度等待不占用委托。交接、接管或另一笔撤单都可能先完成。
                    pending = Some(book.begin_cancel(key)?);
                    if scope.background() && book.lock().session.cancel_sent(key) {
                        return Err(Error::unavailable("撤单已发送，等待原委托终态"));
                    }
                    charge.confirm()?;
                    authorized = true;
                    Ok(())
                })?;
                if let Some(row) = receipt {
                    if row.key != *key {
                        return Err(Error::invalid("撤单回执身份不匹配"));
                    }
                    events::accept_order(&a, row, None)?;
                }
                Ok(())
            };
            let result = if let Some(replay) = book.replay() {
                let fields = json!({"operation":"cancel_order","symbol":key.0,"order_id":key.1});
                let execution = s
                    .identity
                    .execution_id
                    .as_deref()
                    .filter(|_| manual_event.is_none());
                replay.command(execution, fields, send, |fields, _| {
                    fields["success"] = json!(true)
                })
            } else {
                send()
            };
            charge.finish(result.as_ref().err(), Some(key.1.clone()))?;
            result?;
            book.expire_orders();
            Ok(())
        });
        if authorized
            && !result
                .as_ref()
                .is_err_and(|e| e.details["cancel_rejected"] == true)
        {
            book.lock().session.mark_cancel_sent(key);
        }
        drop(pending);
        if let Err(e) = &mut result {
            let outcome = if e.details["cancel_rejected"] == true {
                "rejected"
            } else if authorized {
                e.details["cancel_unknown"] = json!(true);
                "unknown"
            } else {
                "blocked"
            };
            book.lock().record_failure((
                event,
                "cancel_order".into(),
                outcome.into(),
                key.0.clone(),
                Some(key.1.clone()),
                e.message.clone(),
                a.clock.now(),
            ));
            a.activity_changed();
        }
        result
    }

    pub(in crate::runtime) fn recent_orders(&self, symbol: Option<&str>) -> Result<Response> {
        Ok(self.read("recent_orders", symbol, None, None)?.0)
    }

    fn recent_trade_rows(&self, symbol: Option<&str>, discovery: &Value) -> Result<Vec<Fill>> {
        let a = self.account()?;
        // 全账户查询按实际品种计量，不在发现品种前预扣首笔。
        let response = if symbol.is_none() && a.plugin.manifest["metered_recent_trades"] == true {
            with_session(&a, false, |s| {
                self.request("metered_recent_trades", discovery, Some(s), None)
            })?
        } else {
            self.read("recent_trades", symbol, None, None)?.0
        };
        Ok(response.trades.unwrap_or_default())
    }

    pub(super) fn recent_fills(
        &self,
        symbol: Option<&str>,
        discovery: &Value,
    ) -> Result<Vec<Fill>> {
        let mut fills = self.recent_trade_rows(symbol, discovery)?;
        self.identify(&mut fills, symbol)?;
        Ok(fills)
    }

    pub(in crate::runtime) fn sync_trades(
        &self,
        symbol: Option<&str>,
        errors: &mut Vec<String>,
        discovery: &Value,
    ) -> Result<usize> {
        let a = self.account()?;
        let mut fills = self.recent_fills(symbol, discovery)?;
        let count = fills.len();
        if a.uses_catalog() {
            let keys = fills
                .iter()
                .map(|f| format!("{}.{}", f.row.0 .2, f.row.0 .0))
                .collect::<Vec<_>>();
            let specs = crate::instrument::load(&a.path, "", &keys)?;
            for (fill, key) in fills.iter_mut().zip(keys) {
                if let Some(spec) = specs.get(&key) {
                    fill.unit = Some(spec.multiplier);
                }
            }
        }
        a.ledger
            .trades(fills.into_iter().map(|f| (f.row, f.unit)), errors)?;
        Ok(count)
    }
    pub(in crate::runtime) fn plan_prices(
        &self,
        assets: &Header,
        prices: &[(&str, f64)],
        facts: &Value,
    ) -> Result<Prices> {
        let symbols = prices
            .iter()
            .filter(|(_, w)| *w != 0.)
            .map(|(s, _)| *s)
            .collect::<Vec<_>>();
        let account = self.account()?;
        let instruments = self.specs(
            &prices
                .iter()
                .map(|(s, _)| s.to_string())
                .collect::<Vec<_>>(),
        )?;
        let mut quotes = self.request_quotes(&symbols, QuoteUse::Snapshot, &instruments)?;
        let pricing = pricing::Pricing::new(&account, assets, prices.iter().copied(), &quotes)?;
        let mut inputs = Vec::new();
        let mut rejected = HashMap::new();
        for &(symbol, weight) in prices {
            let rule = pricing::rules(
                facts["trade_rules"].get(symbol),
                facts["target_mode"] == "quantity",
            );
            let quote = quotes.remove(symbol);
            match pricing.price(
                symbol,
                weight,
                &rule,
                instruments.get(symbol),
                quote.as_ref(),
                None,
                crate::runtime::execution::planning::selected_algorithm(
                    &account,
                    &facts["algorithm"],
                    &facts["product_algorithms"],
                    symbol,
                )?,
            )? {
                Price::Ready(spec, conversion, _) => {
                    inputs.push((symbol.to_owned(), weight, spec, conversion))
                }
                Price::Rejected(row, error) => {
                    let mut result = crate::runtime::execution::output::sizing_row(
                        symbol,
                        &row,
                        None,
                        account.plugin.id(),
                    );
                    if error.is_some() {
                        result["error"] = json!(error);
                    }
                    rejected.insert(symbol.to_owned(), result);
                }
            }
        }
        Ok((inputs, rejected))
    }
}
