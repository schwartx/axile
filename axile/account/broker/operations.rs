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
        let day = if a.descriptor()["daily_limits"] == true {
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

    pub fn quotes(&self, symbols: &[&str], subscribe: bool) -> Result<HashMap<String, PriceData>> {
        if symbols.is_empty() {
            return Ok(HashMap::new());
        }
        let a = self.account()?;
        let keys = symbols
            .iter()
            .copied()
            .map(String::from)
            .collect::<Vec<_>>();
        let specs = self.specs(&keys)?;
        let contracts = specs
            .iter()
            .map(|(symbol, row)| {
                (
                    symbol,
                    json!({"exchange":row.exchange,"tick":row.tick,"multiplier":row.multiplier}),
                )
            })
            .collect::<HashMap<_, _>>();
        let out = self.query(
            if subscribe { "subscribe" } else { "quotes" },
            json!({"symbols":symbols,"contracts":contracts}),
        )?;
        let mut result = HashMap::new();
        for q in out.quotes {
            events::accept_quote(&self.host, &a, &q)?;
            result.insert(q.row.0.clone(), q);
        }
        Ok(result)
    }

    pub fn prices(
        &self,
        symbols: &[&str],
        reference: bool,
    ) -> Result<HashMap<String, Option<PriceData>>> {
        let mut quotes = self.quotes(symbols, false)?;
        Ok(symbols
            .iter()
            .map(|&s| {
                let mut q = quotes.remove(s);
                if let Some(data) = &mut q {
                    data.valuation_reference = reference;
                }
                (s.to_owned(), q)
            })
            .collect())
    }

    pub fn reference_quote(&self, symbol: &str) -> Result<PriceData> {
        let a = self.account()?;
        let cached = a.quotes.lock().unwrap().last(symbol);
        let mut quote = match cached.filter(|q| q.row.1 > 0.) {
            Some(q) => q,
            None => self
                .quotes(&[symbol], false)?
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
            let charge = Charge::acquire(s, op, symbol, order, ticket, &Value::Null)?;
            let watermark = a.ledger.lock().order_version();
            let r = self.request(name, &json!({"symbol":symbol,"order_id":order}), Some(s));
            charge.finish(r.as_ref().err(), None)?;
            Ok((r?, watermark))
        })
    }

    pub fn refresh_orders(&self, symbol: Option<&str>, ticket: Option<u64>) -> Result<()> {
        let a = self.account()?;
        let (r, watermark) = self.read("open_orders", symbol, None, ticket)?;
        let before = a.ledger.cursor();
        let snapshot = a.ledger.replay().map(|replay| (replay, r.orders.clone()));
        let (accepted, missing) =
            a.ledger
                .lock()
                .reconcile_orders(r.orders, watermark, false, symbol, a.clock.now())?;
        if let Some((replay, rows)) = snapshot {
            let book = a.ledger.lock();
            for i in accepted {
                replay.capture_order(&book, &rows[i].clone().into(), "report");
            }
            replay.capture_invalidated(&missing);
        }
        if a.ledger.finish(before)? {
            a.orders_changed();
        }
        Ok(())
    }

    pub fn reconcile_order(&self, key: &Key, ticket: Option<u64>) -> Result<()> {
        let a = self.account()?;
        let (mut r, watermark) = self.read("order", Some(&key.0), Some(&key.1), ticket)?;
        if r.orders.len() > 1 || r.orders.first().is_some_and(|o| o.0 != *key) {
            return Err(Error::invalid("委托查询返回的身份不匹配"));
        }
        let before = a.ledger.cursor();
        let snapshot = a
            .ledger
            .replay()
            .zip(r.orders.first())
            .map(|(r, o)| (r, o.clone().into()));
        let (accepted, _, _) = a.ledger.lock().confirm_order(
            key.clone(),
            r.orders.pop(),
            watermark,
            a.clock.now(),
            ticket.is_none(),
        )?;
        if let Some((r, o)) = snapshot.filter(|_| accepted) {
            r.capture_order(&a.ledger.lock(), &o, "report");
        }
        if a.ledger.finish(before)? {
            a.orders_changed();
        }
        Ok(())
    }

    pub fn recent(&self, name: &str, symbol: Option<&str>) -> Result<Response> {
        let (mut r, _) = self.read(name, symbol, None, None)?;
        if name == "recent_trades" {
            self.identify(&mut r.trades, symbol)?;
        }
        Ok(r)
    }

    fn identify(&self, rows: &mut [TradeRow], symbol: Option<&str>) -> Result<()> {
        let a = self.account()?;
        if a.descriptor()["settlement_queries"] != true {
            return Ok(());
        }
        for row in rows.iter_mut() {
            normalize_fill(row);
        }
        let missing = {
            let book = a.ledger.lock();
            rows.iter().any(|r| book.trade_order(r).is_none())
        };
        if missing {
            let orders = self.read("recent_orders", symbol, None, None)?.0.orders;
            {
                let mut book = a.ledger.lock();
                for o in orders {
                    book.session.associate_order(&o.0, &o.2)?;
                }
                book.settle_trades();
            }
            a.ledger.publish_trades()?;
            a.orders_changed();
        }
        let book = a.ledger.lock();
        for row in rows {
            row.1 .0 = book
                .trade_order(row)
                .ok_or_else(|| Error::invalid("成交缺少唯一可验证的委托关联"))?;
        }
        Ok(())
    }

    pub fn order_trades(&self, key: &Key) -> Result<Vec<TradeRow>> {
        let (mut r, _) = self.read("order_trades", Some(&key.0), Some(&key.1), None)?;
        self.identify(&mut r.trades, Some(&key.0))?;
        r.trades.retain(|t| t.0 .0 == key.0 && t.1 .0 == key.1);
        Ok(r.trades)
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
        let (mut r, _) = self.read("order_trades", Some(&key.0), Some(&key.1), ticket)?;
        self.identify(&mut r.trades, Some(&key.0))?;
        for (row, asset) in r.trades.into_iter().zip(r.trade_assets) {
            if row.0 .0 == key.0 && row.1 .0 == key.1 {
                events::accept_trade(&a, row, None, &asset, None)?;
            }
        }
        Ok(())
    }

    pub fn repair_trades(&self) -> Result<Vec<Value>> {
        let a = self.account()?;
        let fills = self.read("recent_trades", None, None, None)?.0.trades;
        let keys = fills
            .iter()
            .map(|r| r.0 .0.clone())
            .collect::<HashSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        let specs = self.specs(&keys)?;
        let day = a.ledger.lock().current_trading_day().to_owned();
        let mut seen = HashSet::new();
        let mut result = Vec::new();
        for ((symbol, date, exchange, id), (_, time, volume, price, _), info, _) in fills {
            if day != date || date.is_empty() || exchange.is_empty() || time.is_empty() {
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
        event: &str,
        ticket: Option<u64>,
        before: &mut (dyn FnMut() -> Result<()> + Send),
    ) -> Result<bool> {
        let a = self.account()?;
        let book = &a.ledger;
        if !book.begin_cancel(key.clone()) {
            return if event.is_empty() {
                Ok(false)
            } else {
                Err(Error::unavailable("该委托已有撤单请求在途"))
            };
        }
        let result = with_session(&a, false, |s| {
            let charge = Charge::acquire(
                s,
                "cancel_order",
                Some(&key.0),
                Some(&key.1),
                ticket,
                &Value::Null,
            )?;
            let identity = book
                .lock()
                .session
                .get(key)
                .and_then(|o| o.row(key).2.native_identity);
            let id = serde_json::to_string(&identity)?;
            let r = AxCancelRequest {
                symbol: S::borrow(&key.0),
                order_id: S::borrow(&key.1),
                event_id: S::borrow(event),
                identity: S::borrow(&id),
            };
            let mut send = || {
                self.cancel(s, &r, &mut |_| {
                    before()?;
                    if a.market_schedule == axile_accounting::market::MarketSchedule::CnStock
                        && !a.stock_cancel_allowed()
                    {
                        return Err(Error::unavailable(
                            "当前股票交易阶段不允许撤单，保留原委托并继续核实终态",
                        ));
                    }
                    charge.confirm()
                })
            };
            let result = if let Some(replay) = book.replay() {
                let fields = json!({"operation":"cancel_order","symbol":key.0,"order_id":key.1});
                let execution = if event.is_empty() {
                    s.identity.execution_id.as_deref()
                } else {
                    None
                };
                replay.command(execution, fields, send, |fields, _| {
                    fields["success"] = json!(true)
                })
            } else {
                send()
            };
            charge.finish(result.as_ref().err(), Some(key.1.clone()))?;
            let response = result?;
            if let Some(row) = response.orders.into_iter().next() {
                if row.0 != *key {
                    return Err(Error::invalid("撤单回执身份不匹配"));
                }
                events::accept_order(&a, row)?;
            }
            book.expire_orders();
            Ok(true)
        });
        book.end_cancel(key);
        if let Err(e) = &result {
            let rejected = e.details["cancel_rejected"] == true;
            book.lock().record_failure((
                event.into(),
                "cancel_order".into(),
                if rejected { "rejected" } else { "unknown" }.into(),
                key.0.clone(),
                Some(key.1.clone()),
                e.message.clone(),
                a.clock.now(),
            ));
            a.changed("FAILURE");
            if rejected {
                return Ok(false);
            }
        }
        result
    }
}

use crate::runtime::execution::pricing::{self, Price};
use axile_accounting::assets::Header;
type Prices = (Vec<pricing::PricedTarget>, HashMap<String, Value>);

impl Broker {
    pub fn connected(&self) -> Result<bool> {
        Ok(self.state()?["connected"] == true)
    }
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
        Ok(self.recent("recent_orders", symbol)?.orders)
    }
    pub(in crate::runtime) fn recent_trades(&self, symbol: Option<&str>) -> Result<Vec<TradeRow>> {
        Ok(self.recent("recent_trades", symbol)?.trades)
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
    pub(in crate::runtime) fn split_positions(&self) -> Result<bool> {
        Ok(self.state()?["split_positions"] == true)
    }
    pub(in crate::runtime) fn account_mark(&self) -> Result<Value> {
        Ok(self.state()?["account_mark"].take())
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
        let mut quotes = self.prices(&symbols, false)?;
        let pricing = pricing::Pricing::new(&account, assets, prices.iter().copied(), &quotes)?;
        let mut inputs = Vec::new();
        let mut rejected = HashMap::new();
        for &(symbol, weight) in prices {
            let rule = pricing::rules(
                facts["trade_rules"].get(symbol),
                facts["target_mode"] == "quantity",
            );
            let quote = quotes.remove(symbol).flatten();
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
                        &account.broker_type,
                    );
                    rejected.insert(symbol.to_owned(), result);
                }
            }
        }
        Ok((inputs, rejected))
    }
}
