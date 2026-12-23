use super::*;
use axile_trading::{settle_follow, Request};
use std::collections::BTreeMap;

type Targets = BTreeMap<String, f64>;

impl Record {
    pub(super) fn crosses(&self, price: f64) -> bool {
        self.kind == "MARKET"
            || if self.direction == "BUY" {
                price <= self.price
            } else {
                price >= self.price
            }
    }
}

impl Book {
    pub(super) fn positions(&self) -> impl Iterator<Item = &Value> {
        self.assets["positions"].as_array().into_iter().flatten()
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
        let assets = if args["refresh"] == true {
            book.assets.clone()
        } else {
            let symbols: Vec<_> = book.quantities(false)?.into_keys().collect();
            book.quotes = json!({});
            self.fetch(book, &symbols)?;
            if self.stock() {
                self.stocks(book, None)?.0
            } else {
                let (assets, report, _) = self.contract_settlement(book, None)?;
                if args["execution_id"]
                    .as_str()
                    .is_some_and(|id| !id.is_empty())
                    && !symbols.is_empty()
                {
                    self.save(book, assets.clone())?;
                    ensure!(report["liquidated"] != true, "本轮发生强平，不再调仓");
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
            [
                assets["raw"].as_str().unwrap_or_default(),
                "",
                "",
                null,
                null,
                [],
                null,
                {},
                null,
                true
            ]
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
                    p["raw"].as_str().unwrap_or_default(),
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
        reply(c, json!({"snapshot":[header,positions]}));
        Ok(())
    }

    fn stocks(&self, book: &Book, trade: Option<(&Record, f64, f64)>) -> Result<(Value, Fill)> {
        let previous = book.quantities(false)?;
        let mut targets = previous.clone();
        let mut fill = Fill::default();
        if let Some((row, qty, price)) = trade {
            let buy = row.direction == "BUY";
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
            let price = match trade {
                Some((order, _, p)) if &order.symbol == s => p,
                _ => book.quotes[s]["last_price"]
                    .as_f64()
                    .context("缺少股票行情")?,
            };
            rows.push((previous.get(s).copied().unwrap_or_default(), target, price));
        }
        let mut assets = book.assets.clone();
        let (status, equity, cash, fee, value, values) = settle_follow(
            assets["total_asset"].as_f64().context("缺少总资产")?,
            assets["available_cash"].as_f64().context("缺少可用资金")?,
            self.config["follow_fee_bps"].as_f64().unwrap_or(5.),
            rows.clone(),
        )
        .map_err(anyhow::Error::msg)?;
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
        assets["positions"]=Value::Array(targets.keys().zip(rows).zip(values).filter(|((_,r),_)|r.1!=0.).map(|((s,(_,qty,price)),v)|{
            json!({"symbol":s,"direction":"多头","volume":qty,"available_volume":qty,"market_value":v,"last_price":price})
        }).collect());
        fill.fee = fee;
        Ok((assets, fill))
    }

    fn contract_settlement(
        &self,
        book: &Book,
        trade: Option<(&Record, f64)>,
    ) -> Result<(Value, Value, f64)> {
        let hedge = self.config["follow_hedge"] == true;
        let mut symbols = book.quantities(false)?;
        let mut targets = None;
        if let Some((row, qty)) = trade {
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
        let contracts = self.contracts(book, &symbols.into_keys().collect::<Vec<_>>())?;
        let unit = trade
            .and_then(|(row, _)| contracts[&row.symbol]["unit"].as_f64())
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
        let mut positions = Vec::new();
        for (key, leg) in data["state"]["legs"]
            .as_object()
            .context("合约结算未返回持仓")?
        {
            let mut detail = data["legs"][key].clone();
            detail["mark"] = leg["mark"].clone();
            detail["pending"] = leg["pending"].clone();
            positions.push(json!({"symbol":leg["symbol"],"direction":if leg["sign"]==1{"多头"}else{"空头"},
                "volume":leg["qty"],"available_volume":leg["qty"],"avg_price":leg["basis"],"market_value":detail["notional"],
                "today_volume":leg["today"],"isolated":leg["isolated"],"raw":detail.to_string()}));
        }
        let raw = json!({"margin":data["margin"],"maintenance":data["maintenance"],"unrealized":data["unrealized"],
            "simulation_status":data["status"],"simulation_report":data["report"]});
        let assets = json!({"total_asset":data["equity"],"available_cash":data["cash"],"positions":positions,
            "currency":book.assets["currency"],"market_value":null,"source":"signal_follow","positions_known":true,
            "contract_state":data["state"],"raw":raw.to_string()});
        Ok((assets, data["report"].take(), unit))
    }

    pub(super) fn settle(
        &self,
        book: &mut Book,
        row: &Record,
        qty: f64,
        price: f64,
    ) -> Result<Fill> {
        let (assets, fill) = if self.stock() {
            self.stocks(book, Some((row, qty, price)))?
        } else {
            let (assets, report, unit) = self.contract_settlement(book, Some((row, qty)))?;
            if report["liquidated"] == true {
                self.save(book, assets)?;
                return Ok(Fill {
                    rejection: "强平后禁止开仓".into(),
                    ..Default::default()
                });
            }
            let mut fill = Fill {
                unit,
                fee: report["fee"].as_f64().context("缺少手续费")?,
                ..Default::default()
            };
            for f in report["fills"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|f| f["forced"] != true)
            {
                let price = f["price"].as_f64().context("缺少成交价")?;
                if !row.crosses(price) {
                    return Ok(Fill {
                        rejection: "可成交盘口已超出限价".into(),
                        ..Default::default()
                    });
                }
                if fill.volume == 0. {
                    fill.opening = f["open"] == true;
                }
                let volume = f["quantity"].as_f64().context("缺少成交量")?;
                fill.volume += volume;
                fill.price += volume * price;
            }
            if fill.volume == 0. {
                let reason = report["issues"][0].as_str().unwrap_or("未成交");
                return Ok(Fill {
                    rejection: reason.into(),
                    ..Default::default()
                });
            }
            fill.price /= fill.volume;
            (assets, fill)
        };
        if fill.volume > 0. {
            self.save(book, assets)?;
        }
        Ok(fill)
    }
}
