use super::*;
use crate::runtime::{catalog::InstrumentRules, pb, price::PriceData};
use axile_accounting::{activity::normalize_fill, resident::Key};
use std::collections::{HashMap, HashSet};

impl Broker {
    pub fn connect(&self, login: bool) -> Result<()> {
        self.query("connect", json!({"login":login}))?;
        *self.account()?.instrument_epoch.lock().unwrap() = crate::runtime::id();
        Ok(())
    }

    pub fn income(&self, day: &str) -> Result<Vec<pb::Income>> {
        Ok(serde_json::from_value(
            self.query("income", json!(day))?.value,
        )?)
    }

    pub fn instruments(&self, keys: Vec<String>, by_product: bool) -> Result<Vec<pb::Instrument>> {
        Ok(serde_json::from_value(
            self.query("instruments", json!({"keys":keys,"by_product":by_product}))?
                .value,
        )?)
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

    pub fn rules(&self, symbols: &[&str]) -> Result<HashMap<String, InstrumentRules>> {
        Ok(serde_json::from_value(
            self.query("instrument_rules", json!(symbols))?.value,
        )?)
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
        if symbols.is_empty() && matches!(purpose, QuoteUse::Snapshot) {
            return Ok(HashMap::new());
        }
        let a = self.account()?;
        let mut contracts = json!({});
        for &symbol in symbols {
            if let Some(row) = specs.get(symbol) {
                contracts[symbol] =
                    json!({"exchange":row.exchange,"tick":row.tick,"multiplier":row.multiplier});
            }
        }
        let mut args = json!({"symbols":symbols,"contracts":contracts});
        let operation = match purpose {
            QuoteUse::Snapshot => "quotes",
            QuoteUse::Execution => "subscribe",
            QuoteUse::Valuation => {
                args["valuation"] = Value::Bool(true);
                "subscribe"
            }
        };
        let out = self.query(operation, args)?;
        let mut result = HashMap::new();
        for q in out.quotes {
            if let Some(q) = events::accept_quote(&a, q, None)? {
                result.insert(q.row.0.clone(), q);
            }
        }
        Ok(result)
    }

    pub fn reference_quote(&self, symbol: &str) -> Result<PriceData> {
        let a = self.account()?;
        let cached = a.quotes.lock().unwrap().last(symbol);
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
        name: &str,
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
        let (mut book, before) = a.ledger.begin_report();
        let snapshot = a.ledger.replay().map(|replay| {
            let keys: Vec<_> = r.orders.iter().map(|row| row.0.clone()).collect();
            (replay, keys)
        });
        for row in &r.orders {
            events::check_day(&book, &row.2.trading_day)?;
        }
        let (accepted, missing) =
            book.reconcile_orders(r.orders, watermark, false, symbol, a.clock.now())?;
        if let Some((replay, keys)) = snapshot {
            for i in accepted {
                replay.capture_order(&book, &keys[i], None, "report");
            }
            replay.capture_invalidated(&missing);
        }
        if a.ledger.finish_report(book, before)? {
            a.orders_changed();
        }
        Ok(())
    }

    pub fn reconcile_order(&self, key: &Key, ticket: Option<u64>) -> Result<()> {
        let a = self.account()?;
        let (mut r, watermark) = self.read("order", Some(&key.0), Some(&key.1), ticket)?;
        let Some(row) = r.orders.pop() else {
            return Ok(());
        };
        if !r.orders.is_empty() || row.0 != *key {
            return Err(Error::invalid("委托查询返回的身份不匹配"));
        }
        events::accept_order(&a, row, Some(watermark))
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
            let orders = self.recent_orders(symbol)?;
            let (mut book, before) = a.ledger.begin_report();
            for o in orders {
                events::check_day(&book, &o.2.trading_day)?;
                book.session.associate_order(&o.0, &o.2)?;
            }
            book.settle_trades();
            a.ledger.finish_report(book, before)?;
            a.orders_changed();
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

    #[cfg(feature = "python")]
    pub fn order_trades(&self, key: &Key) -> Result<Vec<TradeRow>> {
        Ok(self
            .order_fills(key, None)?
            .into_iter()
            .map(|f| f.row)
            .collect())
    }

    pub fn rates(&self, name: &str, symbol: &str) -> Result<Value> {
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
        let fills = self
            .read("recent_trades", None, None, None)?
            .0
            .trades
            .unwrap_or_default();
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
        for ((symbol, date, exchange, id), (_, time, volume, price, _), info, _) in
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
        let a = self.account()?;
        let book = &a.ledger;
        if !book.begin_cancel(key.clone()) {
            return Err(Error::unavailable("该委托已有撤单请求在途"));
        }
        let event = manual_event.map_or_else(crate::runtime::id, str::to_owned);
        let mut authorized = false;
        let mut result = with_session(&a, false, |s| {
            let charge =
                Meter::new(s).acquire("cancel_order", Some(&key.0), Some(&key.1), ticket)?;
            let identity = book
                .lock()
                .session
                .get(key)
                .and_then(|o| o.info.native_identity.clone());
            let id = serde_json::to_string(&identity)?;
            let r = AxCancelRequest {
                symbol: S::borrow(&key.0),
                order_id: S::borrow(&key.1),
                event_id: S::borrow(&event),
                identity: S::borrow(&id),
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
                    charge.confirm()?;
                    authorized = true;
                    Ok(())
                })?;
                if let Some(row) = receipt {
                    if row.0 != *key {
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
        book.end_cancel(key);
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
}

use crate::runtime::execution::pricing::{self, Price};
use axile_accounting::assets::Header;
type Prices = (Vec<pricing::PricedTarget>, HashMap<String, Value>);

impl Broker {
    pub fn select_equity(&self, symbols: Option<HashSet<String>>) -> Result<bool> {
        Ok(self.query("select_equity", json!(symbols))?.value == true)
    }
    pub(in crate::runtime) fn cash_flows(&self) -> Result<Value> {
        Ok(self.query("cash_flows", json!(()))?.value)
    }
    pub(in crate::runtime) fn signal_parameters(&self, symbols: Vec<String>) -> Result<Value> {
        Ok(self.query("signal_parameters", json!(symbols))?.value)
    }
    pub(in crate::runtime) fn statement(&self, day: &str) -> Result<Value> {
        Ok(self.query("statement", json!(day))?.value)
    }
    pub(in crate::runtime) fn valuation_quote(&self, symbol: &str) -> Result<Value> {
        Ok(self.reference_quote(symbol)?.payload())
    }
    pub(in crate::runtime) fn recent_orders(&self, symbol: Option<&str>) -> Result<Vec<OrderRow>> {
        Ok(self.read("recent_orders", symbol, None, None)?.0.orders)
    }
    pub(super) fn recent_fills(&self, symbol: Option<&str>) -> Result<Vec<Fill>> {
        let mut fills = self
            .read("recent_trades", symbol, None, None)?
            .0
            .trades
            .unwrap_or_default();
        self.identify(&mut fills, symbol)?;
        Ok(fills)
    }

    pub(in crate::runtime) fn sync_trades(
        &self,
        symbol: Option<&str>,
        errors: &mut Vec<String>,
    ) -> Result<usize> {
        let a = self.account()?;
        let mut fills = self.recent_fills(symbol)?;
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
    pub(in crate::runtime) fn history_prices(
        &self,
        symbol: &str,
        closes: Vec<i64>,
    ) -> Result<HashMap<i64, f64>> {
        Ok(serde_json::from_value(
            self.query("history_prices", json!({"symbol":symbol,"closes":closes}))?
                .value,
        )?)
    }
    pub(in crate::runtime) fn history_trades(&self, orders: &[Value]) -> Result<Vec<Value>> {
        Ok(serde_json::from_value(
            self.query("history_trades", json!(orders))?.value,
        )?)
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
            )? {
                Price::Ready(spec, conversion, _) => {
                    inputs.push((symbol.to_owned(), weight, spec, conversion))
                }
                Price::Rejected(row, _) => {
                    let result = crate::runtime::execution::output::sizing_row(
                        symbol,
                        &row,
                        None,
                        account.plugin.id(),
                    );
                    rejected.insert(symbol.to_owned(), result);
                }
            }
        }
        Ok((inputs, rejected))
    }
}
