//! 每个账户连接共享一份不可变行情。盘口、成交和标记价有各自的观测时间。
use super::{ledger::Ledger, price::PyPrice};
use axile_accounting::{assets::QuoteWindow, resident::Marked};
use axile_storage::python::json_to_py;
use pyo3::{exceptions::PyKeyError, prelude::*};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

#[derive(Default)]
struct Entry {
    book: Option<Py<PyPrice>>,
    last: Option<Py<PyPrice>>,
    mark: Option<(f64, i64)>,
}

impl Entry {
    fn merge_mark(&mut self, py: Python<'_>) -> PyResult<()> {
        if let Some(book) = &mut self.book {
            let mut q = book.get().clone();
            q.mark_price = self.mark.map(|m| m.0);
            *book = Py::new(py, q)?;
        }
        Ok(())
    }
}

#[derive(Clone, Default)]
#[pyclass(
    frozen,
    from_py_object,
    name = "AccountQuotes",
    module = "axile.shared._native._trading"
)]
pub(super) struct Quotes(Arc<Mutex<HashMap<String, Entry>>>);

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

#[pymethods]
impl Quotes {
    #[new]
    fn new() -> Self {
        Self::default()
    }
    // CTP 的盘口与成交可能只有一项有效。不同来源分别判断时间，不能刷新另一项的时间戳。
    #[pyo3(signature=(quote, *, book=true, last=true, latest_allowed=None))]
    fn update(
        &self,
        py: Python<'_>,
        quote: Py<PyPrice>,
        book: bool,
        last: bool,
        latest_allowed: Option<f64>,
    ) -> PyResult<()> {
        let mut rows = self.0.lock().unwrap();
        let q = quote.get();
        let row = rows.entry(q.row.0.clone()).or_default();
        let current = |old: &Option<Py<PyPrice>>| {
            old.as_ref().is_none_or(|p| {
                q.timestamp >= p.get().timestamp
                    || latest_allowed.is_some_and(|limit| p.get().timestamp as f64 > limit)
            })
        };
        if last && q.row.1.is_finite() && q.row.1 > 0. && current(&row.last) {
            row.last = Some(quote.clone_ref(py));
        }
        if book && current(&row.book) {
            row.book = Some(quote);
            if row.mark.is_some() {
                row.merge_mark(py)?;
            }
        }
        Ok(())
    }
    pub(super) fn get(&self, py: Python<'_>, symbol: &str) -> Option<Py<PyPrice>> {
        self.0
            .lock()
            .unwrap()
            .get(symbol)?
            .book
            .as_ref()
            .map(|q| q.clone_ref(py))
    }
    fn last(&self, py: Python<'_>, symbol: &str) -> Option<Py<PyPrice>> {
        self.0
            .lock()
            .unwrap()
            .get(symbol)?
            .last
            .as_ref()
            .map(|q| q.clone_ref(py))
    }
    fn __getitem__(&self, py: Python<'_>, symbol: &str) -> PyResult<Py<PyPrice>> {
        self.get(py, symbol)
            .ok_or_else(|| PyKeyError::new_err(symbol.to_owned()))
    }
    fn __contains__(&self, symbol: &str) -> bool {
        self.0
            .lock()
            .unwrap()
            .get(symbol)
            .is_some_and(|r| r.book.is_some())
    }
    fn snapshot(&self, py: Python<'_>, symbols: Vec<String>) -> HashMap<String, Py<PyPrice>> {
        let rows = self.0.lock().unwrap();
        symbols
            .into_iter()
            .filter_map(|s| rows.get(&s)?.book.as_ref().map(|q| (s, q.clone_ref(py))))
            .collect()
    }
    #[pyo3(signature=(symbol=None))]
    fn clear(&self, symbol: Option<&str>) {
        let mut rows = self.0.lock().unwrap();
        if let Some(s) = symbol {
            rows.remove(s);
        } else {
            rows.clear();
        }
    }
    fn mark(
        &self,
        py: Python<'_>,
        symbol: String,
        price: f64,
        time: i64,
        now: i64,
        age: u64,
    ) -> PyResult<()> {
        if now.abs_diff(time) > age {
            return Ok(());
        }
        let mut rows = self.0.lock().unwrap();
        let row = rows.entry(symbol).or_default();
        if row.mark.is_none_or(|m| time > m.1) {
            row.mark = Some((price, time));
            row.merge_mark(py)?;
        }
        Ok(())
    }
    fn clear_marks(&self, py: Python<'_>, symbol: Option<&str>) -> PyResult<()> {
        let mut rows = self.0.lock().unwrap();
        for (s, r) in rows.iter_mut() {
            if symbol.is_none_or(|k| k == s) && r.mark.take().is_some() {
                r.merge_mark(py)?;
            }
        }
        rows.retain(|_, r| r.mark.is_some() || r.book.is_some() || r.last.is_some());
        Ok(())
    }
    fn clear_books(&self) {
        self.0.lock().unwrap().retain(|_, r| {
            r.book = None;
            r.last = None;
            r.mark.is_some()
        });
    }
    fn estimate_last(
        &self,
        py: Python<'_>,
        ledger: &Ledger,
        stock: bool,
        closed: bool,
        window: QuoteWindow,
    ) -> PyResult<Py<PyAny>> {
        let mut book = ledger.lock();
        let inputs = {
            let rows = self.0.lock().unwrap();
            book.symbols()
                .into_iter()
                .filter_map(|s| {
                    let q = rows.get(s)?.last.as_ref()?.get();
                    Some((
                        s.to_owned(),
                        (
                            q.row.1,
                            q.volume_multiple
                                .filter(|m| !stock && m.is_finite() && *m != 0.),
                            q.update_time.clone(),
                            q.timestamp as f64,
                        ),
                    ))
                })
                .collect()
        };
        let mut result = match book
            .estimate_last(stock, closed, inputs, window)
            .map_err(super::ledger::error)?
        {
            Some((
                base,
                observed,
                available,
                prices,
                (equity, rows, expired, projected),
                pending,
                until,
            )) => {
                let positions: Vec<_> = rows
                    .into_iter()
                    .map(|(_, r)| {
                        let (price, stamp) = &prices[r.0];
                        position(r, *price, stamp.as_deref(), stock, false)
                    })
                    .collect();
                json!({"status":"ok","base":base,"observed_at":observed,"available":available,"equity":equity,
                    "expired":expired,"projected":projected,"reconciling":pending,"valid_until":until,"positions":positions})
            }
            None => json!({"status":"refresh"}),
        };
        drop(book);
        if stock && result["status"] == "ok" {
            result["price_basis"] = json!("last");
        }
        json_to_py(py, &result)
    }
    #[allow(clippy::too_many_arguments)]
    fn estimate_futures(
        &self,
        py: Python<'_>,
        ledger: &Ledger,
        revision: u64,
        day: String,
        window: QuoteWindow,
        ready: bool,
        sessions: HashMap<String, (Option<f64>, bool, bool)>,
        mut until: Option<f64>,
    ) -> PyResult<Py<PyAny>> {
        let (now, age, future) = window;
        let updates = {
            let rows = self.0.lock().unwrap();
            sessions
                .into_iter()
                .map(|(s, (unit, closed, valid))| {
                    let q = rows
                        .get(&s)
                        .and_then(|r| r.last.as_ref())
                        .map(|p| p.get())
                        .filter(|q| q.trading_day == day && q.row.1.is_finite() && q.row.1 > 0.);
                    let fresh = ready
                        && q.is_some_and(|q| {
                            q.timestamp > 0
                                && q.received_at > 0.
                                && (-future..=age).contains(&(now - q.timestamp as f64 / 1000.))
                                && (0. ..=age).contains(&(now - q.received_at))
                        });
                    let candidate = q.filter(|_| fresh || closed).map(|q| {
                        if fresh && !closed {
                            let end = (q.timestamp as f64 / 1000.).min(q.received_at) + age;
                            until = Some(until.map_or(end, |v| v.min(end)));
                        }
                        (q.row.1, q.timestamp as f64, Some(q.update_time.clone()))
                    });
                    (s, (unit, candidate, closed, valid, fresh))
                })
                .collect()
        };
        let mut book = ledger.lock();
        let result = match book.estimate_futures(revision, day, now * 1000., updates) {
            None => json!({"status":"quotes","valid_until":until}),
            Some((
                (equity, rows, expired, projected),
                prices,
                pending,
                (base, available, observed),
            )) => {
                let positions: Vec<_> = rows
                    .into_iter()
                    .map(|(_, r)| {
                        let q = prices.get(r.0).filter(|_| r.5);
                        position(
                            r,
                            q.map(|p| p.0),
                            q.and_then(|p| p.2.as_deref()),
                            false,
                            true,
                        )
                    })
                    .collect();
                json!({"status":"ok","base":base,"available":available,"observed_at":observed,"equity":equity,
                    "positions":positions,"projected":projected||pending,"reconciling":pending,"expired":expired,"valid_until":until})
            }
        };
        drop(book);
        json_to_py(py, &result)
    }
    fn estimate_wallet(
        &self,
        py: Python<'_>,
        ledger: &Ledger,
        now: i64,
        age: u64,
    ) -> PyResult<Py<PyAny>> {
        let mut book = ledger.lock();
        let marks = {
            let rows = self.0.lock().unwrap();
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
                local(
                    dt.call_method1("fromisoformat", (result["observed_at"].as_str().unwrap(),))?,
                )?,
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
}
