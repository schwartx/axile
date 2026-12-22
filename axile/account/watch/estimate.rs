//! 账户订阅从同一份行情选择价格，账本核算后在这里组装展示字段。
use crate::runtime::{
    clock::{iso, local},
    ledger::{error, Ledger},
    price::PyPrice,
    quotes::Quotes,
    Account, Result,
};
use axile_accounting::{
    assets::Basis,
    resident::{LedgerResult, Marked},
    Market,
};
use axile_storage::python::json_to_py;
use pyo3::prelude::*;
use serde_json::{json, Value};
use std::collections::HashMap;

pub(in crate::runtime) const DEFAULT_QUOTE_MAX_AGE_SECONDS: f64 = 30.;
pub(in crate::runtime) const QUOTE_FUTURE_TOLERANCE_SECONDS: f64 = 1.;

type QuoteWindow = (f64, f64, f64);

fn direction(long: bool) -> &'static str {
    if long {
        "多头"
    } else {
        "空头"
    }
}

fn position(
    row: Marked<'_>,
    price: Option<f64>,
    stamp: Option<&str>,
    stock: bool,
    ctp: bool,
) -> Value {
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
    if ctp {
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
    select: impl Fn(&Basis, &str, Option<&PyPrice>) -> (Market, Option<String>, Option<f64>),
) -> LedgerResult<Value> {
    let mut book = ledger.lock();
    let ctp = revision.is_some();
    if !book.valid() || revision.is_some_and(|r| r != book.revision()) {
        return Ok(if ctp {
            json!({"status":"quotes","valid_until":until})
        } else {
            json!({"status":"refresh"})
        });
    }
    let Some(basis) = book.session.basis.as_ref() else {
        return Ok(json!({"status":"refresh"}));
    };
    let (base, observed) = basis.observation();
    let observed = observed.to_owned();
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
            let (market, stamp, expires) = select(basis, symbol, q);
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
            if ctp && !row.5 {
                return position(row, None, None, stock, ctp);
            }
            position(row, market.price, stamp.as_deref(), stock, ctp)
        })
        .collect();
    let mut result = json!({"status":"ok","base":base,"observed_at":observed,"available":available,
        "equity":equity,"expired":expired,"projected":projected || (ctp && pending),
        "reconciling":pending,"valid_until":until,"positions":positions});
    if stock {
        result["price_basis"] = json!("last");
    }
    Ok(result)
}

impl Account {
    pub(super) fn estimate(&self, subscribed: bool) -> Result<Value> {
        match self.broker_type.as_str() {
            "gm" => {
                let symbols = self.ledger.read(|book| {
                    if subscribed && book.valid() {
                        book.symbols().into_iter().map(String::from).collect()
                    } else {
                        Default::default()
                    }
                });
                if !self.broker.select_equity(symbols)? {
                    return Ok(Value::Null);
                }
            }
            "tq" => {}
            _ => return self.broker.estimate(subscribed),
        }
        if !subscribed {
            return Ok(Value::Null);
        }
        let quotes = self.quotes.lock().unwrap().clone();
        let point = self.clock.shanghai();
        let now = point.timestamp_micros() as f64 / 1e6;
        let stock = self.descriptor()["session"] == "cn_stock";
        let age = DEFAULT_QUOTE_MAX_AGE_SECONDS;
        let future = QUOTE_FUTURE_TOLERANCE_SECONDS;
        let (closed, until) = if stock {
            let (closed, end) = self.stock_valuation_window(point);
            (closed, Some(end as f64))
        } else {
            (false, None)
        };
        Ok(positions(
            &quotes,
            &self.ledger,
            stock,
            None,
            until,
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
                    return (market, None, None);
                };
                // GM 按单精度重估，比较快照时保留原始报价。
                let price = if stock {
                    q.stock_reference_price()
                } else {
                    q.row.1
                };
                if !price.is_finite() || price <= 0. {
                    return (market, None, None);
                }
                if market.price != Some(price) {
                    market.price = Some(if stock { price as f32 as f64 } else { price });
                }
                market.unit = q
                    .volume_multiple
                    .filter(|m| !stock && m.is_finite() && *m != 0.);
                (
                    market,
                    Some(q.update_time.clone()),
                    (!closed).then_some(q.timestamp as f64 / 1000. + age),
                )
            },
        )?)
    }
}

#[pyfunction]
#[allow(clippy::too_many_arguments)]
pub(in crate::runtime) fn estimate_futures(
    py: Python<'_>,
    quotes: &Quotes,
    ledger: &Ledger,
    revision: u64,
    day: String,
    window: QuoteWindow,
    ready: bool,
    sessions: HashMap<String, (bool, bool)>,
    until: Option<f64>,
) -> PyResult<Py<PyAny>> {
    let (now, age, future) = window;
    let result = positions(
        quotes,
        ledger,
        false,
        Some(revision),
        until,
        |basis, symbol, q| {
            let (closed, valid) = sessions.get(symbol).copied().unwrap_or_default();
            let mut market = Market {
                unit: None,
                closed,
                valid: valid && basis.matches_day(&day),
                price: None,
            };
            let Some(q) = q.filter(|q| market.valid && q.trading_day == day && q.timestamp > 0)
            else {
                return (market, None, None);
            };
            let time = q.timestamp as f64 / 1000.;
            let fresh = ready
                && q.received_at > 0.
                && (-future..=age).contains(&(now - time))
                && (0. ..=age).contains(&(now - q.received_at));
            if !fresh && !(closed && time <= now) {
                return (market, None, None);
            }
            market.price = Some(q.row.1);
            (
                market,
                Some(q.update_time.clone()),
                (!closed).then_some(time.min(q.received_at) + age),
            )
        },
    )
    .map_err(error)?;
    json_to_py(py, &result)
}

#[pyfunction]
pub(in crate::runtime) fn estimate_wallet(
    quotes: &Quotes,
    py: Python<'_>,
    ledger: &Ledger,
    now: i64,
    age: u64,
) -> PyResult<Py<PyAny>> {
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
            let observed = axile_storage::parse_time_us(observed)
                .map_err(pyo3::exceptions::PyValueError::new_err)?;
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
    drop(book);
    json_to_py(py, &result)
}
