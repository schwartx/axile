//! 账户级 PyO3 边界。每个调用方持有独立实例，不保留 Python 对象。
use axile_accounting::{AccountLedger, Holding, Leg, LiveLedger, Mark, Market, Offset, Snapshot};
use pyo3::{
    exceptions::PyValueError,
    prelude::*,
    types::{PyDict, PyList},
};
use std::collections::HashMap;

#[pyclass(name = "AccountLedger", module = "axile.server._native._simulation")]
pub(super) struct PyLedger {
    live: LiveLedger,
    strict: bool,
    fills: HashMap<String, f64>,
}

type SnapshotRow = (
    String,
    bool,
    f64,
    f64,
    Option<f64>,
    Option<f64>,
    Option<f64>,
    Option<f64>,
    Option<f64>,
    f64,
    bool,
);
type PositionRow<'a> = (&'a str, bool, f64, Option<f64>, Option<f64>, f64);
type OrderRow = (String, String, f64, Option<bool>, f64);
type QuoteRow = (Option<f64>, Option<f64>, bool, bool);

// 位置和金额分别打包，Python 只需将这两组数据映射到页面字段。
type Quantities = (f64, Option<f64>, Option<f64>, f64, f64);
type Amounts = (
    Option<f64>,
    Option<f64>,
    Option<f64>,
    Option<f64>,
    Option<f64>,
);
type Marked<'a> = (&'a str, bool, Quantities, Amounts, bool, bool);
type Updates<'a> = (Option<f64>, Vec<(usize, Marked<'a>)>, bool, bool);

fn sign(long: bool) -> i8 {
    if long {
        1
    } else {
        -1
    }
}

fn snapshot(balance: f64, rows: &Bound<'_, PyList>) -> PyResult<AccountLedger> {
    let mut book = AccountLedger::new(balance, Vec::with_capacity(rows.len()));
    for row in rows.iter() {
        let (
            symbol,
            long,
            qty,
            today,
            cost,
            previous_settlement,
            price,
            profit,
            unit,
            frozen,
            expired,
        ): SnapshotRow = row.extract()?;
        if !(qty > 0. && qty.is_finite() && today >= 0. && today <= qty) {
            return Err(PyValueError::new_err("合约持仓数量或今仓无效"));
        }
        book.restore(
            symbol,
            sign(long),
            Snapshot {
                qty,
                today,
                cost,
                previous_settlement,
                price,
                profit,
            },
            unit,
            frozen,
            expired,
        );
    }
    Ok(book)
}

fn marked(leg: &Leg<Holding>, mark: Mark) -> Marked<'_> {
    let p = &leg.position;
    let frozen = leg.data.frozen_volume().max(0.);
    (
        leg.symbol.as_str(),
        leg.sign > 0,
        (
            p.qty,
            p.today,
            p.today.map(|n| p.qty - n),
            frozen,
            (p.qty - frozen).max(0.),
        ),
        (
            mark.value,
            p.cost(mark.unit),
            p.average(mark.unit),
            mark.daily,
            mark.change,
        ),
        mark.closed,
        mark.valid,
    )
}

fn market(&(price, unit, closed, valid): &QuoteRow) -> Market {
    Market {
        price,
        unit,
        closed,
        valid,
    }
}

#[pymethods]
impl PyLedger {
    #[new]
    #[pyo3(signature = (balance, rows, *, strict=false, traded=None))]
    fn new(
        balance: f64,
        rows: &Bound<'_, PyList>,
        strict: bool,
        traded: Option<f64>,
    ) -> PyResult<Self> {
        Ok(Self {
            live: LiveLedger::new(snapshot(balance, rows)?, traded),
            strict,
            fills: HashMap::new(),
        })
    }

    fn observe(
        &mut self,
        balance: f64,
        rows: &Bound<'_, PyList>,
        traded: Option<f64>,
        missing: f64,
    ) -> PyResult<()> {
        self.live.observe(snapshot(balance, rows)?, traded, missing);
        Ok(())
    }

    #[getter]
    fn waiting(&self) -> bool {
        self.live.waiting()
    }

    #[getter]
    fn reconciling(&self) -> bool {
        self.live.reconciling
    }

    fn freeze(&mut self, symbol: &str, long: bool, change: f64) {
        self.live.freeze(symbol, sign(long), change);
    }

    #[pyo3(signature = (symbol, long, fill, opening, today, unit=None, *, order_id=None))]
    #[allow(clippy::too_many_arguments)]
    fn apply(
        &mut self,
        symbol: &str,
        long: bool,
        fill: (f64, f64),
        opening: bool,
        today: Option<f64>,
        unit: Option<f64>,
        order_id: Option<&str>,
    ) -> bool {
        let (qty, price) = fill;
        if !qty.is_finite()
            || qty <= 0.
            || !price.is_finite()
            || price <= 0.
            || today.is_some_and(|v| !v.is_finite())
            || unit.is_some_and(|v| !v.is_finite() || v <= 0.)
        {
            return false;
        }
        let offset = if opening {
            Offset::Open { today: true }
        } else if let Some(today) = today {
            Offset::Close { today }
        } else {
            Offset::AutoClose {
                strict: self.strict,
            }
        };
        if !self
            .live
            .apply(symbol, sign(long), qty, price, offset, unit)
        {
            return false;
        }
        if let Some(id) = order_id {
            *self.fills.entry(id.to_owned()).or_default() += qty;
        }
        true
    }

    #[pyo3(signature = (orders=None))]
    fn positions(&self, orders: Option<Vec<OrderRow>>) -> Option<Vec<PositionRow<'_>>> {
        let mut rows: Vec<_> = self
            .live
            .book()
            .legs
            .iter()
            .map(|leg| {
                let p = &leg.position;
                (
                    leg.symbol.as_str(),
                    leg.sign > 0,
                    p.qty,
                    p.today,
                    p.cost(leg.data.unit),
                    leg.data.frozen_volume(),
                )
            })
            .collect();
        // 每次从基准加本次在场的平仓委托，重复读取不会重复冻结。
        if let Some(orders) = orders {
            for (id, symbol, filled, closing, remaining) in orders {
                if self.fills.get(&id).copied().unwrap_or(0.) != filled {
                    return None;
                }
                if let Some(long) = closing {
                    let row = rows
                        .iter_mut()
                        .find(|row| row.0 == symbol && row.1 == long)?;
                    row.5 += remaining;
                }
            }
        }
        Some(rows)
    }

    fn matches(&self, other: &Self) -> bool {
        self.live.book().matches(other.live.book())
    }

    fn mark(
        &self,
        quotes: HashMap<String, QuoteRow>,
    ) -> (Option<f64>, Vec<Marked<'_>>, bool, bool) {
        let book = self.live.book();
        let mut rows = Vec::with_capacity(book.legs.len());
        let mut expired = false;
        let mut projected = self.live.pending_freezes();
        let totals = book.mark(
            |leg| {
                let &(price, unit, closed, valid) = quotes
                    .get(&leg.symbol)
                    .unwrap_or(&(None, None, false, true));
                leg.data.quote(price, unit, closed, valid)
            },
            |leg, mark| {
                expired |= !mark.valid;
                projected |= leg.data.frozen_change != 0.;
                if leg.position.qty > 0. {
                    rows.push(marked(leg, mark));
                }
            },
        );
        (totals.equity, rows, expired, projected)
    }

    fn mark_updates(&mut self, quotes: &Bound<'_, PyDict>) -> PyResult<Updates<'_>> {
        for (symbol, row) in quotes {
            self.live.update(symbol.extract()?, market(&row.extract()?));
        }
        let mut rows = Vec::with_capacity(quotes.len());
        let (equity, expired, projected) = self
            .live
            .mark(|index, leg, mark| rows.push((index, marked(leg, mark))));
        Ok((equity, rows, expired, projected))
    }
}
