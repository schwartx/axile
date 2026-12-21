//! 账户订阅从同一份行情选择价格，账本核算后在这里组装展示字段。
use crate::runtime::{
    ledger::{error, Ledger},
    price::PyPrice,
    quotes::Quotes,
};
use axile_accounting::{assets::Basis, resident::Marked, Market};
use axile_storage::python::json_to_py;
use pyo3::prelude::*;
use serde_json::{json, Value};
use std::collections::HashMap;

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
) -> PyResult<Value> {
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
                .and_then(|r| r.last.as_ref())
                .map(|p| p.get());
            let (market, stamp, expires) = select(basis, symbol, q);
            if let Some(end) = expires {
                until = Some(until.map_or(end, |v| v.min(end)));
            }
            prices.insert(symbol.to_owned(), (market, stamp));
        }
    }
    let (equity, rows, expired, projected) = book.mark_updates(|s| prices[s].0).map_err(error)?;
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

#[pyfunction]
pub(in crate::runtime) fn estimate_last(
    py: Python<'_>,
    quotes: &Quotes,
    ledger: &Ledger,
    stock: bool,
    closed: bool,
    window: QuoteWindow,
) -> PyResult<Py<PyAny>> {
    let (now, age, future) = window;
    let result = positions(quotes, ledger, stock, None, None, |basis, symbol, q| {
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
        if market.price != Some(q.row.1) {
            market.price = Some(if stock {
                q.row.1 as f32 as f64
            } else {
                q.row.1
            });
        }
        market.unit = q
            .volume_multiple
            .filter(|m| !stock && m.is_finite() && *m != 0.);
        (
            market,
            Some(q.update_time.clone()),
            (!closed).then_some(q.timestamp as f64 / 1000. + age),
        )
    })?;
    json_to_py(py, &result)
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
    sessions: HashMap<String, (Option<f64>, bool, bool)>,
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
            let (unit, closed, valid) = sessions.get(symbol).copied().unwrap_or_default();
            let mut market = Market {
                unit,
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
    )?;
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
            let until = rows
                .iter()
                .map(|r| r.5 .1)
                .min()
                .map(|t| (t as f64 + age as f64) / 1000.);
            let positions: Vec<_> = rows.into_iter().map(|row| {
                    let (s,long,volume,free,avg,(price,time),value,profit,converted) = row;
                    json!({"symbol":s,"direction":direction(long),"volume":volume,"available_volume":free,
                        "avg_price":avg,"price":price,"market_value":value,"quote_time":time,
                        "unrealized_pnl":converted,"closed":false,"pnl":null,"open_price":avg,"mark_price":price,
                        "native_unrealized_pnl":profit})
                }).collect();
            json!({"status":"ok","valid_until":until,"price_basis":"mark","base":base,"available":available,
                    "equity":equity,"observed_at":observed,"positions":positions,"projected":projected,"expired":false,"reconciling":pending})
        }
    };
    drop(book);
    let out = json_to_py(py, &result)?;
    if result["status"] == "ok" {
        let dt = py.import("datetime")?.getattr("datetime")?;
        let local = |stamp: Bound<'_, PyAny>| -> PyResult<String> {
            stamp
                .call_method0("astimezone")?
                .call_method0("isoformat")?
                .extract()
        };
        out.bind(py).set_item(
            "observed_at",
            local(dt.call_method1("fromisoformat", (result["observed_at"].as_str().unwrap(),))?)?,
        )?;
        for row in out.bind(py).get_item("positions")?.try_iter()? {
            let row = row?;
            let t = row.get_item("quote_time")?.extract::<f64>()?;
            row.set_item(
                "quote_time",
                local(dt.call_method1("fromtimestamp", (t / 1000.,))?)?,
            )?;
        }
    }
    Ok(out)
}
