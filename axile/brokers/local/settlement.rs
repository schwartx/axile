use super::*;
use axile_trading::{settle_stock_fills, Request};
use chrono::Datelike;
use std::{collections::BTreeMap, sync::Arc};

type StockBudget = BTreeMap<String, (f64, [Option<f64>; 2], Option<(u32, u32)>, Option<u64>)>;
type Targets = BTreeMap<String, f64>;

struct Settlement {
    assets: Value,
    report: Value,
    unit: f64,
    forced: Vec<Arc<Record>>,
}

// 撮合只产生候选结果。报单未获授权时，成交、强平和资产变动都不能生效。
#[derive(Default)]
pub(super) struct Matched {
    fill: Fill,
    forced: Vec<Arc<Record>>,
    assets: Option<Value>,
}

impl Record {
    fn liquidation(f: &Value, contracts: &Value, currency: &Value) -> Result<Self> {
        let (symbol, side) = f["key"]
            .as_str()
            .and_then(|key| key.rsplit_once(':'))
            .context("缺少强平持仓方向")?;
        let volume = f["quantity"].as_f64().context("缺少强平数量")?;
        let at = DateTime::from_timestamp_millis(f["time"].as_i64().context("缺少强平时间")?)
            .context("无效强平时间")?;
        let mut row = Self {
            trace_owner: AxTraceContext::default(),
            id: format!("liquidation-{}", uuid::Uuid::new_v4().simple()),
            symbol: symbol.to_owned(),
            side: side.to_owned(),
            direction: if side == "LONG" { "SELL" } else { "BUY" }.into(),
            kind: "MARKET".into(),
            volume,
            price: 0.,
            time: at.to_rfc3339(),
            currency: currency.as_str().context("缺少强平币种")?.to_owned(),
            cancel_time: None,
            pending: false,
            trades: vec![],
            fill: Fill {
                volume,
                price: f["price"].as_f64().context("缺少强平价格")?,
                fee: f["fee"].as_f64().context("缺少手续费")?
                    + f["penalty"].as_f64().context("缺少强平费用")?,
                realized_pnl: f["pnl"].as_f64(),
                unit: contracts[symbol]["unit"].as_f64().context("缺少强平乘数")?,
                ..Default::default()
            },
        };
        row.trades.push(Trade {
            id: row.id.clone(),
            time: row.time.clone(),
            fill: row.fill.clone(),
        });
        Ok(row)
    }

    pub(super) fn limit(&self) -> Option<f64> {
        (self.kind == "LIMIT").then_some(self.price)
    }
}

fn local_day(now: DateTime<chrono::Utc>) -> chrono::NaiveDate {
    now.with_timezone(&chrono::FixedOffset::east_opt(8 * 3600).unwrap())
        .date_naive()
}

impl Book {
    pub(super) fn positions(&self) -> impl Iterator<Item = &Value> {
        self.assets["positions"].as_array().into_iter().flatten()
    }

    fn release_stock_purchases(&mut self, now: DateTime<chrono::Utc>) -> Result<()> {
        let date = local_day(now).num_days_from_ce();
        // T+2 可同时存在两批待解锁买入。按成交时确定的可卖日期逐批释放。
        for p in self.assets["positions"]
            .as_array_mut()
            .into_iter()
            .flatten()
        {
            if !p["stock_unlocks"].is_object() {
                continue;
            }
            let mut pending: BTreeMap<i32, f64> =
                serde_json::from_value(p["stock_unlocks"].clone())?;
            let release: f64 = pending.range(..=date).map(|(_, n)| n).sum();
            if release > 0. {
                let free = p["available_volume"].as_f64().context("缺少股票可卖数量")?;
                ensure!(
                    free + release <= p["volume"].as_f64().context("缺少持仓数量")?,
                    "证券解锁数量超出持仓"
                );
                // @trace {symbol} 到期解锁 {release} 股，解锁前可卖 {free} 股
                trace!(symbol = p["symbol"].as_str(), release, free);
                p["available_volume"] = json!(free + release);
                pending.retain(|day, _| *day > date);
                p["stock_unlocks"] = json!(pending);
            }
        }
        // 只释放模拟买入造成的冻结，不能把用户手工指定的不可用股数也放开。
        if !self
            .positions()
            .any(|p| p["today_volume"].as_f64().is_some_and(|v| v > 0.))
        {
            return Ok(());
        }
        let shanghai = chrono::FixedOffset::east_opt(8 * 3600).unwrap();
        let updated = self.assets["update_time"]
            .as_str()
            .context("缺少股票持仓时间")?;
        let bought = DateTime::parse_from_rfc3339(updated)?
            .with_timezone(&shanghai)
            .date_naive();
        let today = now.with_timezone(&shanghai).date_naive();
        if axile_accounting::calendar::next_trading_day(bought).is_some_and(|day| day <= today) {
            for p in self.assets["positions"]
                .as_array_mut()
                .into_iter()
                .flatten()
            {
                let bought = p["today_volume"].as_f64().unwrap_or_default();
                let free = p["available_volume"].as_f64().context("缺少股票可卖数量")?;
                let volume = p["volume"].as_f64().context("缺少股票持仓数量")?;
                let available = (free + bought).min(volume);
                if bought > 0. {
                    // @trace {symbol} 隔日解锁，前次买入 {bought} 股，可卖量从 {free} 变为 {available}
                    trace!(
                        symbol = p["symbol"].as_str(),
                        bought,
                        free,
                        available,
                        volume
                    );
                }
                p["available_volume"] = json!(available);
                p["today_volume"] = json!(0.);
            }
        }
        Ok(())
    }

    fn quantities(&self, hedge: bool) -> Result<Targets> {
        let mut targets = Targets::new();
        for p in self.positions() {
            let s = p["symbol"].as_str().context("缺少持仓标的")?;
            let qty = p["volume"].as_f64().context("缺少持仓数量")?;
            let short = p["direction"] == "空头";
            if hedge {
                targets.insert(format!("{s}:{}", if short { "SHORT" } else { "LONG" }), qty);
            } else {
                targets.insert(s.to_owned(), if short { -qty } else { qty });
            }
        }
        Ok(targets)
    }

    fn state(&self) -> Result<Value> {
        if !self.assets["contract_state"].is_null() {
            return Ok(self.assets["contract_state"].clone());
        }
        let mut legs = json!({});
        for p in self.positions() {
            if p["volume"].as_f64() == Some(0.) {
                continue;
            }
            let s = p["symbol"].as_str().context("缺少持仓标的")?;
            let short = p["direction"] == "空头";
            let key = format!("{s}:{}", if short { "SHORT" } else { "LONG" });
            let mark = &self.quotes[s]["last_price"];
            legs[key] = json!({"symbol":s,"sign":if short{-1}else{1},"qty":p["volume"],"basis":mark,"mark":mark,
                "today":p["today_volume"].as_f64().unwrap_or_default(),"isolated":p["isolated"]});
        }
        Ok(json!({"wallet":self.assets["total_asset"],"legs":legs}))
    }
}

impl Local {
    pub(super) fn assets(&self, book: &mut Book, args: &Value, c: &AxCall) -> Result<()> {
        if self.stock() {
            let previous = book.assets["positions"].clone();
            book.release_stock_purchases(self.now()?)?;
            if previous != book.assets["positions"]
                && previous
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|p| p["stock_unlocks"].is_object())
            {
                let assets = book.assets.clone();
                self.save(book, assets)?;
            }
        }
        let mut liquidated = false;
        let assets = if args["refresh"] == true {
            book.assets.clone()
        } else {
            let symbols: Vec<_> = book.quantities(false)?.into_keys().collect();
            if args["background"] != true {
                // 持仓会重新估值，空仓挂单仍需用已准备的完整快照撮合下一帧盘口。
                let pending = book
                    .records
                    .iter()
                    .filter(|r| r.pending)
                    .map(|r| r.symbol.as_str())
                    .collect::<std::collections::HashSet<_>>();
                for cache in [&mut book.quotes, &mut book.contracts] {
                    if let Some(rows) = cache.as_object_mut() {
                        rows.retain(|s, _| pending.contains(s.as_str()));
                    }
                }
            }
            self.fetch(book, &symbols)?;
            if self.stock() {
                // 拒单也会触发收尾资金刷新。保留本轮估值，不能退回上次成交的权益。
                let (assets, _) = self.stocks(book, None)?;
                book.assets = assets.clone();
                assets
            } else {
                let Settlement {
                    assets,
                    report,
                    forced,
                    ..
                } = self.contract_settlement(book, None)?;
                liquidated = report["liquidated"] == true;
                if !symbols.is_empty() && assets["contract_state"] != book.assets["contract_state"]
                {
                    if args["background"] == true
                        && !liquidated
                        && report["funding"].as_f64() == Some(0.)
                        && !book.assets["contract_state"].is_null()
                    {
                        book.assets = assets.clone();
                    } else {
                        self.save(book, assets.clone())?;
                    }
                }
                for row in forced {
                    book.records.push(row.clone());
                    unsafe {
                        c.orders.unwrap()(c.ctx, &row.order(), 1);
                    }
                    row.emit(c, None)?;
                }
                assets
            }
        };
        let now = self.now()?;
        let header = json!([
            assets["total_asset"],
            assets["available_cash"],
            assets["market_value"],
            assets["currency"],
            [now.to_rfc3339(), now.timestamp_millis()],
            assets["source"],
            ["", "", null, null, [], null, {}, null, true, null]
        ]);
        let positions: Vec<_> = assets["positions"]
            .as_array()
            .context("持仓格式无效")?
            .iter()
            .map(|p| {
                json!([
                    p["symbol"],
                    p["direction"] != "空头",
                    p["volume"],
                    p.get("available_volume").unwrap_or(&p["volume"]),
                    p["market_value"],
                    p["avg_price"],
                    p["last_price"],
                    p["quote_asset"],
                    [
                        [
                            p["today_volume"],
                            p["position_cost"],
                            p["previous_settlement_price"],
                            p["position_profit"],
                            p["volume_multiple"]
                        ],
                        "",
                        "",
                        "",
                        p["frozen"],
                        [],
                        [null, null, null, false, null, null, null]
                    ]
                ])
            })
            .collect();
        let kind = if liquidated {
            "liquidation"
        } else {
            "snapshot"
        };
        reply(c, json!({(kind):[header,positions]}));
        Ok(())
    }

    fn stocks(&self, book: &Book, trade: Option<(&Record, f64, f64)>) -> Result<(Value, Fill)> {
        let previous = book.quantities(false)?;
        let mut availability = BTreeMap::new();
        for p in book.positions() {
            let symbol = p["symbol"].as_str().context("缺少持仓标的")?;
            let free = p["available_volume"].as_f64().context("缺少股票可卖数量")?;
            let today = p["today_volume"].as_f64().unwrap_or_default();
            let pending: BTreeMap<i32, f64> = match p.get("stock_unlocks").filter(|v| !v.is_null())
            {
                Some(value) => serde_json::from_value(value.clone())?,
                None => BTreeMap::new(),
            };
            let deferred = pending.values().fold(0.0, |total, qty| total + qty);
            // @trace {symbol} 持仓 {volume}，可卖 {free}，待解锁 T+1 {today}，T+2 {deferred}
            trace!(symbol, volume = p["volume"].as_f64(), free, today, deferred);
            availability.insert(symbol, (free, today, pending));
        }
        let mut targets = previous.clone();
        let mut fill = Fill::default();
        if let Some((row, qty, price)) = trade {
            let buy = row.direction == "BUY";
            let (free, today, pending) = availability.entry(&row.symbol).or_default();
            if buy {
                let trade_n = book.securities[&row.symbol]["trade_n"].as_u64();
                // @trace {symbol} 按 T+{trade_n} 试算买入 {qty} 股
                trace!(row.symbol, trade_n, qty);
                match trade_n {
                    Some(0) => *free += qty,
                    Some(1) => *today += qty,
                    Some(2) => {
                        use axile_accounting::calendar::next_trading_day;
                        let unlock = next_trading_day(local_day(self.now()?))
                            .and_then(next_trading_day)
                            .context("证券可卖日期超出交易日历")?;
                        *pending.entry(unlock.num_days_from_ce()).or_default() += qty;
                    }
                    _ => bail!("{} 缺少有效的证券交易制度，请更新证券资料", row.symbol),
                }
            } else if qty > *free {
                // @trace {symbol} 卖出 {qty} 股超过可卖 {free} 股，拒绝撮合
                trace!(row.symbol, qty, free);
                return Ok((
                    book.assets.clone(),
                    Fill {
                        rejection: "卖出数量超过可卖数量".into(),
                        ..Default::default()
                    },
                ));
            } else {
                *free -= qty;
            }
            *targets.entry(row.symbol.clone()).or_default() += if buy { qty } else { -qty };
            fill = Fill {
                volume: qty,
                price,
                unit: 1.,
                opening: buy,
                ..Default::default()
            };
        }
        let mut rows = Vec::new();
        for (s, &target) in &targets {
            let mark = book.quotes[s]["last_price"]
                .as_f64()
                .context("缺少股票行情")?;
            let price = match trade {
                Some((order, _, p)) if &order.symbol == s => p,
                _ => mark,
            };
            rows.push((
                previous.get(s).copied().unwrap_or_default(),
                target,
                price,
                mark,
            ));
        }
        let mut assets = book.assets.clone();
        let fee_bps = self.config["follow_fee_bps"].as_f64().unwrap_or(5.);
        let (status, equity, cash, fee, value, values) = settle_stock_fills(
            assets["total_asset"].as_f64().context("缺少总资产")?,
            assets["available_cash"].as_f64().context("缺少可用资金")?,
            fee_bps,
            rows.clone(),
        )
        .map_err(anyhow::Error::msg)?;
        // @trace 股票模拟结算结果 {status}，费用 {fee}，可用资金 {cash}
        trace!(status, fee, fee_bps, cash, equity, value);
        if status != "settled" {
            return Ok((
                assets,
                Fill {
                    rejection: status.into(),
                    ..Default::default()
                },
            ));
        }
        assets["total_asset"] = json!(equity);
        assets["available_cash"] = json!(cash);
        assets["market_value"] = json!(value);
        assets["positions"] = Value::Array(
            targets
                .keys()
                .zip(rows)
                .zip(values)
                .filter(|((_, row), _)| row.1 != 0.)
                .map(|((symbol, (_, qty, _, mark)), value)| {
                    let (free, today, pending) = &availability[symbol.as_str()];
                    let mut position = json!({"symbol":symbol,"direction":"多头","volume":qty,"available_volume":free,
                    "today_volume":today,"market_value":value,"last_price":mark});
                    if !pending.is_empty() {
                        position["stock_unlocks"] = json!(pending);
                    }
                    position
                })
                .collect(),
        );
        fill.fee = fee;
        Ok((assets, fill))
    }

    fn contract_settlement(&self, book: &mut Book, trade: Option<&Record>) -> Result<Settlement> {
        let hedge = self.config["follow_hedge"] == true;
        let mut symbols = book.quantities(false)?;
        let mut targets = None;
        if let Some(row) = trade {
            let qty = row.volume - row.fill.volume;
            symbols.entry(row.symbol.clone()).or_default();
            let mut amounts = book.quantities(hedge)?;
            let key = if hedge {
                format!("{}:{}", row.symbol, row.side)
            } else {
                row.symbol.clone()
            };
            let increase = (row.direction == "BUY") != (hedge && row.side == "SHORT");
            *amounts.entry(key).or_default() += if increase { qty } else { -qty };
            targets = Some(amounts);
        }
        let mut contracts = self.contracts(book, &symbols.into_keys().collect::<Vec<_>>())?;
        if let Some(row) = trade {
            let contract = &mut contracts[&row.symbol];
            contract["book"]["order_limit"] = json!(row.limit());
            let used = &book.assets["contract_state"]["consumed"][&row.symbol];
            trace::depth(
                row,
                &book.quotes[&row.symbol],
                used[0].as_i64(),
                used[if row.direction == "BUY" { 1 } else { 2 }].as_f64(),
            );
            trace::contract(contract, self.streaming());
            if self.streaming()
                && row.kind == "LIMIT"
                && row.volume >= contract["min_qty"].as_f64().context("缺少最小委托数量")?
                && row.volume
                    * contract["mark"].as_f64().context("缺少标记价")?
                    * contract["unit"].as_f64().context("缺少合约乘数")?
                    >= contract["min_value"].as_f64().context("缺少最小名义价值")?
            {
                // 最小委托门槛只校验原单，不能拦截已受理的余量。
                contract["min_value"] = json!(0.);
                contract["min_qty"] = json!(0.);
            }
        }
        let unit = trade
            .and_then(|row| contracts[&row.symbol]["unit"].as_f64())
            .unwrap_or_default();
        let mut coverage = json!({});
        for (s, c) in contracts.as_object().unwrap() {
            coverage[s] = json!(c["events"].as_array().map_or(0, Vec::len));
        }
        let request: Request = serde_json::from_value(
            json!({"state":book.state()?,"contracts":contracts,"targets":targets,"hedge":hedge}),
        )?;
        let mut data = serde_json::to_value(request.run().map_err(anyhow::Error::msg)?)?;
        data["report"]["coverage"] = coverage;
        trace::settlement(&data);
        let mut positions = Vec::new();
        for (key, leg) in data["state"]["legs"]
            .as_object()
            .context("合约结算未返回持仓")?
        {
            let detail = &data["legs"][key];
            trace::position(key, leg, detail);
            positions.push(json!({"symbol":leg["symbol"],"direction":if leg["sign"]==1{"多头"}else{"空头"},
                "volume":leg["qty"],"available_volume":leg["qty"],"avg_price":leg["basis"],"market_value":detail["notional"],
                "today_volume":leg["today"],"isolated":leg["isolated"]}));
        }
        let assets = json!({"total_asset":data["equity"],"available_cash":data["cash"],"positions":positions,
            "currency":book.assets["currency"],"market_value":null,"source":"signal_follow","positions_known":true,
            "contract_state":data["state"]});
        let report = data["report"].take();
        let mut forced = Vec::new();
        for f in report["fills"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|f| f["forced"] == true)
        {
            forced.push(Arc::new(Record::liquidation(
                f,
                &contracts,
                &book.assets["currency"],
            )?));
        }
        Ok(Settlement {
            assets,
            report,
            unit,
            forced,
        })
    }

    fn stock_depth(
        book: &Book,
        symbol: &str,
        buy: bool,
        limit: Option<f64>,
    ) -> Result<(axile_trading::OrderBook, Value, &'static str, f64)> {
        let quote = book
            .quotes
            .get(symbol)
            .with_context(|| format!("缺少行情：{symbol}"))?;
        let side = if buy { "bought" } else { "sold" };
        let mut used = book.assets["stock_depth"][symbol].clone();
        let depth: axile_trading::OrderBook = serde_json::from_value(json!({
            "bids":quote["bids"],"asks":quote["asks"],"order_limit":limit,"depth_id":quote["depth_id"]
        }))?;
        let previous = used["key"].as_i64();
        let key = depth.checked_depth_key(
            quote["timestamp"].as_i64().context("缺少股票行情时间")?,
            previous,
        )?;
        if previous != Some(key) {
            used = json!({"key":key});
        }
        let prior = used[side].as_f64().unwrap_or_default();
        Ok((depth, used, side, prior))
    }

    pub(super) fn check_stock_budget(&self, book: &Book, targets: StockBudget) -> Result<()> {
        let held: BTreeMap<_, _> = book
            .positions()
            .filter_map(|p| Some((p["symbol"].as_str()?, p)))
            .collect();
        let mut fills = Vec::new();
        for (symbol, (target, limits, lot, cap)) in targets {
            let position = held.get(symbol.as_str()).copied().unwrap_or(&Value::Null);
            let volume = position["volume"].as_f64().unwrap_or_default();
            let delta = target - volume;
            let buy = delta > 0.;
            let requested = if buy {
                delta
            } else {
                (-delta).min(position["available_volume"].as_f64().unwrap_or_default())
            };
            if requested <= 0. {
                continue;
            }
            let limit = limits[usize::from(!buy)];
            let (depth, _, _, prior) = Self::stock_depth(book, &symbol, buy, limit)?;
            let mut take = depth.stock_orders(buy, prior);
            let mut held = volume;
            let mut left = requested;
            while left > 0. {
                let part = axile_accounting::engine::stock_order_quantity(
                    &symbol,
                    left,
                    !buy && requested == volume,
                    lot,
                    cap,
                );
                if part <= 0. {
                    break;
                }
                ensure!(fills.len() < 10000, "模拟拆单数量过多");
                left -= part;
                let (qty, price) = take(part);
                if qty <= 0. {
                    break;
                }
                let after = if buy { held + qty } else { held - qty };
                fills.push((held, after, price, price));
                held = after;
                if qty < part {
                    break;
                }
            }
        }
        // 先卖后买，手续费按每笔成交分别取整，与实际结转一致。
        fills.sort_by_key(|(before, after, ..)| after > before);
        let equity = book.assets["total_asset"].as_f64().context("缺少总资产")?;
        let mut cash = book.assets["available_cash"]
            .as_f64()
            .context("缺少可用资金")?;
        let fee = self.config["follow_fee_bps"].as_f64().unwrap_or(5.);
        for fill in fills {
            let (status, _, balance, ..) =
                settle_stock_fills(equity, cash, fee, vec![fill]).map_err(anyhow::Error::msg)?;
            ensure!(
                status == "settled",
                "模拟调仓资金不足，计入手续费后无法完成本轮交易"
            );
            cash = balance;
        }
        Ok(())
    }

    pub(super) fn settle(
        &self,
        book: &mut Book,
        matched: Matched,
    ) -> Result<(Fill, Vec<Arc<Record>>)> {
        if let Some(assets) = matched.assets {
            self.save(book, assets)?;
        }
        Ok((matched.fill, matched.forced))
    }

    pub(super) fn match_order(&self, book: &mut Book, row: &Record) -> Result<Matched> {
        if self.stock() {
            book.release_stock_purchases(self.now()?)?;
            let buy = row.direction == "BUY";
            let (depth, mut used, side, prior) =
                Self::stock_depth(book, &row.symbol, buy, row.limit())?;
            trace::depth(
                row,
                &book.quotes[&row.symbol],
                used["key"].as_i64(),
                Some(prior),
            );
            let (qty, price) = depth.stock_orders(buy, prior)(row.volume);
            if qty == 0. {
                return Ok(Matched::default());
            }
            ensure!(
                qty <= row.volume && price.is_finite() && price > 0.,
                "模拟成交量或成交价无效"
            );
            let (mut assets, fill) = self.stocks(book, Some((row, qty, price)))?;
            let assets = (fill.volume > 0.).then(|| {
                used[side] = json!(prior + fill.volume);
                assets["stock_depth"][&row.symbol] = used;
                assets
            });
            return Ok(Matched {
                assets,
                fill,
                ..Default::default()
            });
        }
        let Settlement {
            assets,
            report,
            unit,
            forced,
        } = self.contract_settlement(book, Some(row))?;
        let mut fill = Fill {
            unit,
            ..Default::default()
        };
        for f in report["fills"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|f| f["forced"] != true)
        {
            let price = f["price"].as_f64().context("缺少成交价")?;
            if fill.volume == 0. {
                fill.opening = f["open"] == true;
            }
            let volume = f["quantity"].as_f64().context("缺少成交量")?;
            *fill.realized_pnl.get_or_insert(0.) += f["pnl"].as_f64().context("缺少已实现盈亏")?;
            fill.fee += f["fee"].as_f64().context("缺少手续费")?;
            fill.volume += volume;
            fill.price += (price - fill.price) * (volume / fill.volume);
        }
        if fill.volume == 0. {
            if report["liquidated"] != true {
                let waiting =
                    self.streaming() && row.kind == "LIMIT" && report["waiting_depth"] == true;
                if !waiting {
                    fill.rejection = report["issues"][0].as_str().unwrap_or("未成交").into();
                }
                return Ok(Matched {
                    fill,
                    ..Default::default()
                });
            }
            fill.rejection = "强平后禁止开仓".into();
        } else {
            ensure!(
                fill.volume + row.fill.volume <= row.volume * (1. + 1e-12)
                    && fill.price.is_finite()
                    && fill.price > 0.,
                "模拟成交量或成交价无效"
            );
        }
        Ok(Matched {
            fill,
            forced,
            assets: Some(assets),
        })
    }
}
