use super::*;
use axile_accounting::calendar;
use chrono::{FixedOffset, NaiveDate};

impl Local {
    pub(super) fn fetch(&self, book: &mut Book, symbols: &[String]) -> Result<()> {
        if symbols.is_empty() {
            return Ok(());
        }
        ensure!(
            self.stock()
                || self.market == "cn_futures"
                || self.config["contract_rules"].is_object(),
            "请在合约参数中导入或填写模拟规则并保存"
        );
        let source = &self.config["quote_source"];
        let kind = source["kind"].as_str().context("缺少模拟行情来源")?;
        if kind == "broker" {
            for symbol in symbols {
                ensure!(
                    self.config["contract_rules"]["instruments"][symbol].is_object(),
                    "{symbol} 缺少交易规则，请在合约参数中选择导入参数并补齐缺失"
                );
            }
        }
        let mut starts = json!({});
        for leg in book.assets["contract_state"]["legs"]
            .as_object()
            .into_iter()
            .flat_map(|m| m.values())
        {
            let symbol = leg["symbol"].as_str().context("缺少持仓标的")?;
            let time = leg["time"].as_i64().context("缺少持仓时间")?;
            if starts[symbol].as_i64().is_none_or(|old| time < old) {
                starts[symbol] = time.into();
            }
        }
        let mut rows = if kind == "tushare" {
            tushare::read(source, symbols)?
        } else {
            self.lookup(
                "signal_quotes",
                &json!({"symbols":symbols,"starts":starts,"include_depth_ids":true}),
            )?
        };
        if self.stock() {
            let data = self.lookup("signal_securities", &json!({"symbols":symbols}))?;
            for symbol in symbols {
                book.securities[symbol] = data[symbol].clone();
                // @trace {symbol} 模拟交易制度 T+{trade_n}，最小价格变动 {tick}
                trace!(
                    symbol,
                    trade_n = data[symbol]["trade_n"].as_u64(),
                    tick = data[symbol]["price_tick"].as_f64()
                );
                if let Some(tick) = data[symbol]["price_tick"].as_f64() {
                    if rows[symbol].is_object() {
                        rows[symbol]["price_tick"] = json!(tick);
                    }
                }
            }
        }
        if kind == "ctp" {
            let names: Vec<_> = symbols
                .iter()
                .filter_map(|s| {
                    let exchange = rows[s]["exchange_id"].as_str().filter(|v| !v.is_empty())?;
                    Some((s, format!("{exchange}.{s}")))
                })
                .collect();
            if !names.is_empty() {
                let specs = self.lookup(
                    "catalog",
                    &json!({"symbols":names.iter().map(|(_,k)|k).collect::<Vec<_>>()}),
                )?;
                for (symbol, key) in names {
                    if let Some(spec) = specs.get(key) {
                        rows[symbol]["volume_multiple"] = spec["multiplier"].clone();
                        rows[symbol]["price_tick"] = spec["tick"].clone();
                    }
                }
            }
        }
        for s in symbols {
            let q = &rows[s];
            ensure!(
                q["symbol"] == s.as_str() && q["last_price"].as_f64().is_some_and(|p| p > 0.),
                "{s} 缺少有效模拟行情"
            );
            let time = q["timestamp"]
                .as_i64()
                .filter(|t| *t > 0)
                .context("行情时间无效")?;
            if kind == "tq" {
                let at = DateTime::from_timestamp_millis(time)
                    .context("行情时间无效")?
                    .with_timezone(&FixedOffset::east_opt(8 * 3600).unwrap());
                let day =
                    calendar::trading_day(at.naive_local()).context("行情日期超出交易日历")?;
                rows[s]["trading_day"] = json!(day.format("%Y%m%d").to_string());
            }
        }
        for s in symbols {
            if self.streaming()
                && book.quotes[s]["quote_to_base_rate"] != rows[s]["quote_to_base_rate"]
            {
                book.contracts[s] = Value::Null;
            }
            book.quotes[s] = rows[s].take();
        }
        Ok(())
    }

    pub(super) fn rules(&self, book: &mut Book, symbols: Vec<String>) -> Result<Value> {
        let missing: Vec<_> = symbols
            .iter()
            .filter(|s| book.quotes[*s].is_null())
            .cloned()
            .collect();
        self.fetch(book, &missing)?;
        let mut rules = json!({});
        if self.stock() {
            for s in symbols {
                rules[&s] = json!({"tick":book.quotes[&s]["price_tick"],"multiplier":1.0,"quantity_step":1.0});
            }
        } else {
            let contracts = self.contracts(book, &symbols)?;
            for s in symbols {
                let contract = &contracts[&s];
                let unit = contract["unit"]
                    .as_f64()
                    .filter(|v| *v > 0.)
                    .context("合约乘数无效")?;
                // 结算门槛按账户币种计，报单时需与原币委托价格核对。
                rules[&s] = json!({"tick":contract["tick"],"multiplier":unit,"quantity_step":contract["step"],
                    "min_quantity":contract["min_qty"],"min_reduce_quantity":contract["step"],
                    "min_notional":contract["min_value"].as_f64().map(|n| n/unit)});
            }
        }
        Ok(rules)
    }

    pub(super) fn contracts(&self, book: &mut Book, symbols: &[String]) -> Result<Value> {
        let mut rows = json!({});
        if symbols.is_empty() {
            return Ok(rows);
        }
        let missing: Vec<_> = symbols
            .iter()
            .filter(|s| !self.streaming() || book.contracts[*s].is_null())
            .collect();
        let mut parameters = if missing.is_empty() {
            json!({})
        } else {
            self.lookup("signal_parameters", &json!({"symbols":missing}))?
        };
        if self.market != "cn_futures" && !missing.is_empty() {
            let mut batch = Vec::with_capacity(missing.len());
            for s in missing {
                let q = &book.quotes[s];
                let mut params = parameters[s].take();
                ensure!(params.is_object(), "{s} 缺少保证金和费率参数");
                let rule = &self.config["contract_rules"]["overrides"][s];
                if rule.is_null() {
                    params["isolated"] = json!(self.config["follow_margin_mode"] == "isolated");
                    params["leverage"] = self.config["follow_leverage"].clone();
                } else {
                    params["isolated"] = rule["isolated"].clone();
                    params["leverage"] = rule["leverage"].clone();
                }
                batch.push(json!({"symbol":s,"mark":q["mark_price"],"rate":q["quote_to_base_rate"],"params":params}));
            }
            parameters = self.lookup("signal_contracts", &Value::Array(batch))?;
        }
        for s in symbols {
            let q = &book.quotes[s];
            let mut c = if self.streaming() {
                if !parameters[s].is_null() {
                    book.contracts[s] = parameters[s].take();
                }
                let mut c = book.contracts[s].clone();
                c["mark"] = q["mark_price"].clone();
                c
            } else {
                parameters[s].take()
            };
            if self.market == "cn_futures" {
                ensure!(c.is_object(), "{s} 缺少保证金和费率参数");
                c = self.futures(s, q, c)?;
            }
            let fields = c.as_object_mut().context("模拟合约无效")?;
            let history = fields.remove("history_required") == Some(Value::Bool(true));
            let bound = fields.remove("price_bound").and_then(|b| b.as_f64());
            let mark = fields
                .entry("mark")
                .or_insert_with(|| q["last_price"].clone())
                .as_f64()
                .context("缺少模拟价格")?;
            c["time"] = q["timestamp"].clone();
            c["book"] = json!({"depth_id":q["depth_id"],"bids":q["bids"],"asks":q["asks"],
                "lower":bound.map_or_else(||number(q,"lower_limit_price"),|b|mark*(1.-b)),
                "upper":bound.map_or_else(||number(q,"upper_limit_price"),|b|mark*(1.+b))});
            if let Some(leg) = book.assets["contract_state"]["legs"]
                .as_object()
                .and_then(|m| {
                    m.values()
                        .filter(|v| v["symbol"] == s.as_str())
                        .min_by_key(|v| v["time"].as_i64())
                })
            {
                events(s, leg, q, &mut c, history)?;
            }
            rows[s] = c;
        }
        Ok(rows)
    }

    fn futures(&self, s: &str, q: &Value, mut p: Value) -> Result<Value> {
        let fields = p.as_object_mut().context("缺少期货参数")?;
        ensure!(
            fields
                .remove("instrument_id")
                .as_ref()
                .and_then(Value::as_str)
                == Some(s),
            "{s} 合约与费率参数不匹配"
        );
        ensure!(
            fields.remove("is_relative") != Some(Value::Bool(true)),
            "{s} 必须先合并交易所基准保证金"
        );
        ensure!(
            ![
                "book",
                "events",
                "mark",
                "time",
                "tiers",
                "price_bound",
                "history_required"
            ]
            .iter()
            .any(|k| fields.contains_key(*k)),
            "{s} 请分开提供合约参数和行情事件"
        );
        let mut unit = fields.remove("volume_multiple").and_then(|n| n.as_f64());
        if self.config["quote_source"]["kind"] == "ctp" && q["volume_multiple"].is_number() {
            unit = q["volume_multiple"].as_f64();
            p["tick"] = q["price_tick"].clone();
        }
        ensure!(p["isolated"] != true, "国内期货仅支持账户保证金模式");
        ensure!(
            q["trading_day"].as_str().is_some_and(|s| !s.is_empty()),
            "{s} 缺少交易日"
        );
        p["unit"] = json!(unit
            .filter(|u| *u > 0.)
            .with_context(|| format!("{s} 缺少有效合约乘数"))?);
        p["day"] = q["trading_day"].clone();
        p["step"] = json!(1.);
        p["today_first"] = json!(self.config["follow_today_first"] == true);
        p["single_side_margin"] = json!(self.config["follow_single_margin"] == true);
        Ok(p)
    }
}

fn events(s: &str, leg: &Value, q: &Value, c: &mut Value, history: bool) -> Result<()> {
    let start = leg["time"].as_i64().unwrap_or_default();
    if start == 0 || start >= q["timestamp"].as_i64().unwrap_or_default() {
        return Ok(());
    }
    if let Some(events) = q["follow_events"].as_array() {
        let events: Vec<Value> = events
            .iter()
            .map(|e| {
                if e.is_object() {
                    return e.clone();
                }
                let mut row = json!({"time":e[0],"mark":e[1]});
                if !e[2].is_null() {
                    row["funding"] = e[2].clone();
                }
                row
            })
            .collect();
        if let Some(day) = leg["day"].as_str().filter(|d| !d.is_empty()) {
            let mut next = NaiveDate::parse_from_str(day, "%Y%m%d")?;
            let end =
                NaiveDate::parse_from_str(c["day"].as_str().context("缺少交易日")?, "%Y%m%d")?;
            for event in &events {
                ensure!(
                    event["time"].as_i64().is_some_and(|t| t > start),
                    "{s} 结算事件不在持仓区间"
                );
                if event["delivery"] == true {
                    next = end;
                    break;
                }
                if event["settlement"] == true {
                    next = calendar::next_trading_day(next).context("交易日历不足")?;
                }
            }
            ensure!(
                next == end,
                "{s} 缺少交易日的结算记录，请逐日补充 follow_events"
            );
        }
        c["events"] = Value::Array(events);
    } else if history {
        bail!("{s} 缺少持仓区间的资金费和标记价事件");
    } else if let Some(day) = leg["day"]
        .as_str()
        .filter(|d| !d.is_empty() && c["day"] != *d)
    {
        let next = calendar::next_trading_day(NaiveDate::parse_from_str(day, "%Y%m%d")?)
            .context("交易日历不足")?;
        ensure!(
            c["day"] == next.format("%Y%m%d").to_string() && number(q, "pre_settlement_price") > 0.,
            "{s} 缺少交易日的结算记录，请补充 follow_events"
        );
        c["events"] =
            json!([{"time":c["time"],"mark":q["pre_settlement_price"],"settlement":true}]);
    }
    Ok(())
}

fn number(v: &Value, k: &str) -> f64 {
    v[k].as_f64().unwrap_or_default()
}

pub(super) fn emit(q: &Value, c: &AxCall) -> Result<()> {
    let levels = |key: &str| -> Result<Vec<AxLevel>> {
        let levels: Vec<(f64, f64)> = serde_json::from_value(q[key].clone())?;
        Ok(levels
            .into_iter()
            .map(|(price, volume)| AxLevel { price, volume })
            .collect())
    };
    let bids = levels("bids")?;
    let asks = levels("asks")?;
    let text = |key: &str| S::borrow(q[key].as_str().unwrap_or_default());
    let n = |key: &str| number(q, key);
    let row = AxQuote {
        symbol: text("symbol"),
        last_price: n("last_price"),
        volume: n("volume"),
        turnover: n("turnover"),
        bids: bids.as_ptr(),
        bid_count: bids.len(),
        asks: asks.as_ptr(),
        ask_count: asks.len(),
        timestamp_ms: q["timestamp"].as_i64().unwrap_or_default(),
        lower_limit: n("lower_limit_price"),
        upper_limit: n("upper_limit_price"),
        pre_settlement: n("pre_settlement_price"),
        exchange_id: text("exchange_id"),
        trading_day: text("trading_day"),
        native_symbol: text("native_symbol"),
        volume_multiple: n("volume_multiple"),
        price_tick: n("price_tick"),
        volume_unknown: (q["volume_known"] == false).into(),
        cumulative: (q["volume_is_cumulative"] == true).into(),
        valid_until_us: q["valid_until_us"].as_i64().unwrap_or_default(),
        mark_price: n("mark_price"),
        last_trade_price: n("last_trade_price"),
        quote_to_base_rate: n("quote_to_base_rate"),
        source: text("source"),
        time_basis: text("time_basis"),
        price_basis: text("price_basis"),
        ..Default::default()
    };
    unsafe { c.quotes.unwrap()(c.ctx, &row, 1) };
    Ok(())
}
