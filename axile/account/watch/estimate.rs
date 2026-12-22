//! 账户订阅从同一份行情选择价格，账本核算后在这里组装展示字段。
use crate::runtime::{
    clock::{iso, local},
    ledger::Ledger,
    price::PyPrice,
    quotes::{Quotes, MARK_MAX_AGE_MS},
    Account, Error, Result,
};
use axile_accounting::{assets::Basis, resident::Marked, Market};
use chrono::NaiveDate;
use serde_json::{json, Value};
use std::collections::HashMap;

pub(in crate::runtime) const DEFAULT_QUOTE_MAX_AGE_SECONDS: f64 = 30.;
pub(in crate::runtime) const QUOTE_FUTURE_TOLERANCE_SECONDS: f64 = 1.;

fn direction(long: bool) -> &'static str {
    if long {
        "多头"
    } else {
        "空头"
    }
}

fn position(row: Marked<'_>, price: Option<f64>, stamp: Option<&str>, stock: bool) -> Value {
    let (
        symbol,
        long,
        (volume, today, yesterday, frozen, available),
        (value, cost, average, profit, pnl),
        closed,
        _,
    ) = row;
    let mut out = json!({"symbol":symbol,"direction":direction(long),"volume":volume,
        "available_volume":available,"market_value":value,"price":price,"quote_time":stamp,
        "closed":closed,"pnl":pnl,"today_volume":today,"yesterday_volume":yesterday,
        "position_price":average,"position_cost":cost,"frozen":frozen});
    out[if stock {
        "unrealized_pnl"
    } else {
        "daily_holding_pnl"
    }] = json!(profit);
    if !stock {
        out["position_profit"] = json!(profit);
    } else {
        out["avg_price"] = json!(average);
    }
    out
}

fn positions(
    quotes: &Quotes,
    ledger: &Ledger,
    stock: bool,
    revision: Option<u64>,
    mut until: Option<f64>,
    select: impl Fn(&Basis, &str, Option<&PyPrice>) -> Option<(Market, Option<String>, Option<f64>)>,
) -> Result<Value> {
    let mut book = ledger.lock();
    if revision.is_some_and(|r| r != book.revision()) {
        return Ok(json!({"status":"quotes"}));
    }
    if !book.valid() {
        return Ok(json!({"status":"refresh"}));
    }
    let Some(basis) = book.session.basis.as_ref() else {
        return Ok(json!({"status":"refresh"}));
    };
    let (base, observed) = basis.observation();
    let observed = if !stock {
        iso(local(
            axile_storage::parse_time_us(observed).map_err(Error::invalid)?,
        ))
    } else {
        observed.to_owned()
    };
    let available = book.cash().unwrap().1;
    let pending = book.reconciling() || !book.settled();
    let mut prices = HashMap::new();
    {
        let rows = quotes.read();
        for symbol in book.symbols() {
            let q = rows
                .get(symbol)
                .and_then(|r| {
                    if stock {
                        r.book.as_ref()
                    } else {
                        r.last.as_ref()
                    }
                })
                .map(|p| p.get());
            let Some((market, stamp, expires)) = select(basis, symbol, q) else {
                return Ok(json!({"status":"refresh"}));
            };
            if let Some(end) = expires {
                until = Some(until.map_or(end, |v| v.min(end)));
            }
            prices.insert(symbol.to_owned(), (market, stamp));
        }
    }
    let (equity, rows, expired, projected) = book.mark_updates(|s| prices[s].0)?;
    let positions: Vec<_> = rows
        .into_iter()
        .map(|(_, row)| {
            let (market, stamp) = &prices[row.0];
            if !stock && !row.5 {
                return position(row, None, None, stock);
            }
            position(row, market.price, stamp.as_deref(), stock)
        })
        .collect();
    let mut result = json!({"status":"ok","base":base,"observed_at":observed,"available":available,
        "equity":equity,"expired":expired,"projected":projected || (!stock && pending),
        "reconciling":pending,"valid_until":until,"positions":positions});
    if stock {
        result["price_basis"] = json!("last");
    }
    Ok(result)
}

impl Account {
    pub(super) fn estimate(&self, subscribed: bool) -> Result<Value> {
        if self.descriptor()["realtime_equity"] != true {
            return Ok(Value::Null);
        }
        if self.broker.selects_equity() {
            let symbols = self.ledger.read(|book| {
                (subscribed && book.valid())
                    .then(|| book.symbols().into_iter().map(String::from).collect())
            });
            if !self.broker.select_equity(symbols)? {
                return Ok(Value::Null);
            }
        }
        if !subscribed {
            return Ok(Value::Null);
        }
        let quotes = self.quotes.lock().unwrap().clone();
        match self.descriptor()["session"].as_str() {
            Some("cn_futures") => return self.futures_estimate(&quotes),
            Some("continuous") => return wallet(&quotes, &self.ledger, self.clock.ms()),
            Some("cn_stock") => {}
            _ => return Ok(Value::Null),
        }
        let point = self.clock.shanghai();
        let now = point.timestamp_micros() as f64 / 1e6;
        let age = DEFAULT_QUOTE_MAX_AGE_SECONDS;
        let future = QUOTE_FUTURE_TOLERANCE_SECONDS;
        let (closed, end) = self.stock_valuation_window(point);
        positions(
            &quotes,
            &self.ledger,
            true,
            None,
            Some(end as f64),
            |basis, symbol, q| {
                let mut market = Market {
                    price: basis.snapshot_price(symbol),
                    closed,
                    ..Default::default()
                };
                let Some(q) = q.filter(|q| {
                    q.timestamp as f64 >= basis.observed_ms()
                        && (closed
                            || (q.timestamp > 0
                                && (-future..=age).contains(&(now - q.timestamp as f64 / 1000.))))
                }) else {
                    return Some((market, None, None));
                };
                // 股票按单精度重估，比较快照时保留原始报价。
                let price = q.stock_reference_price();
                if !price.is_finite() || price <= 0. {
                    return Some((market, None, None));
                }
                if market.price != Some(price) {
                    market.price = Some(price as f32 as f64);
                }
                Some((
                    market,
                    Some(q.update_time.clone()),
                    (!closed).then_some(q.timestamp as f64 / 1000. + age),
                ))
            },
        )
    }

    fn futures_estimate(&self, quotes: &Quotes) -> Result<Value> {
        let (day, revision) = self
            .ledger
            .read(|book| (book.current_trading_day().to_owned(), book.revision()));
        if day.is_empty() {
            return Ok(json!({"status":"refresh"}));
        }
        let ready = self.broker.market_status()?.as_deref() == Some("ready");
        let date = NaiveDate::parse_from_str(&day, "%Y%m%d")
            .map_err(|_| Error::invalid("无效的柜台交易日"))?;
        let point = self.clock.shanghai();
        let now = point.timestamp_micros() as f64 / 1e6;
        let age = DEFAULT_QUOTE_MAX_AGE_SECONDS;
        let future = QUOTE_FUTURE_TOLERANCE_SECONDS;
        let result = positions(
            quotes,
            &self.ledger,
            false,
            Some(revision),
            None,
            |basis, symbol, q| {
                let (_, _, windows) = axile_accounting::china_futures::scope(symbol)?;
                let (closed, valid, next) =
                    self.calendar.futures_valuation_window(point, date, windows);
                let mut market = Market {
                    unit: None,
                    closed,
                    valid: valid && basis.matches_day(&day),
                    price: None,
                };
                let Some(q) = q.filter(|q| {
                    market.valid
                        && q.timestamp > 0
                        && if q.trading_day.is_empty() {
                            self.calendar
                                .trading_day(local(q.timestamp * 1000))
                                .is_ok_and(|d| d == day)
                        } else {
                            q.trading_day == day
                        }
                }) else {
                    return Some((market, None, next));
                };
                let time = q.timestamp as f64 / 1000.;
                let fresh = ready
                    && q.received_at > 0.
                    && (-future..=age).contains(&(now - time))
                    && (0. ..=age).contains(&(now - q.received_at));
                if !fresh && !(closed && time <= now) {
                    return Some((market, None, next));
                }
                market.price = Some(q.row.1);
                market.unit = q.volume_multiple.filter(|m| m.is_finite() && *m != 0.);
                let deadline = time.min(q.received_at) + age;
                let expires = if closed {
                    next
                } else {
                    Some(next.map_or(deadline, |end| end.min(deadline)))
                };
                Some((market, Some(q.update_time.clone()), expires))
            },
        )?;
        if self
            .ledger
            .read(|book| book.current_trading_day() != day || book.revision() != revision)
        {
            return Ok(json!({"status":"quotes"}));
        }
        Ok(result)
    }
}

fn wallet(quotes: &Quotes, ledger: &Ledger, now: i64) -> Result<Value> {
    let age = MARK_MAX_AGE_MS;
    let mut book = ledger.lock();
    let marks = {
        let rows = quotes.read();
        book.symbols()
            .into_iter()
            .filter_map(|s| Some((s.to_owned(), rows.get(s)?.mark?)))
            .collect()
    };
    let valid = book.valid();
    let result = match book.estimate_wallet(&marks, now, age) {
        None => json!({"status":if valid {"quotes"} else {"refresh"}}),
        Some(((equity, rows, projected), (base, available, observed), pending)) => {
            let observed = axile_storage::parse_time_us(observed).map_err(Error::invalid)?;
            let until = rows
                .iter()
                .map(|r| r.5 .1)
                .min()
                .map(|t| (t as f64 + age as f64) / 1000.);
            let positions: Vec<_> = rows.into_iter().map(|row| {
                    let (s,long,volume,free,avg,(price,time),value,profit,converted) = row;
                    json!({"symbol":s,"direction":direction(long),"volume":volume,"available_volume":free,
                        "avg_price":avg,"price":price,"market_value":value,"quote_time":iso(local(time * 1000)),
                        "unrealized_pnl":converted,"closed":false,"pnl":null,"open_price":avg,"mark_price":price,
                        "native_unrealized_pnl":profit})
                }).collect();
            json!({"status":"ok","valid_until":until,"price_basis":"mark","base":base,"available":available,
                    "equity":equity,"observed_at":iso(local(observed)),"positions":positions,"projected":projected,"expired":false,"reconciling":pending})
        }
    };
    Ok(result)
}
