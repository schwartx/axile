//! 账户级 PyO3 边界。每个调用方持有独立实例，不保留 Python 对象。
use axile_accounting::{AccountLedger, Holding, Offset, Snapshot};
use pyo3::{exceptions::PyValueError, prelude::*, types::PyList};
use std::collections::HashMap;

#[pyclass(name = "AccountLedger", module = "axile.server._native._simulation")]
pub(super) struct PyLedger {
    book: AccountLedger<Holding>,
    strict: bool,
    // 平仓委托可能先于建仓明细到达。
    pending: Vec<(String, i8, f64)>,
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

fn sign(long: bool) -> i8 {
    if long {
        1
    } else {
        -1
    }
}

#[pymethods]
impl PyLedger {
    #[new]
    #[pyo3(signature = (balance, rows, *, strict=false))]
    fn new(balance: f64, rows: &Bound<'_, PyList>, strict: bool) -> PyResult<Self> {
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
        Ok(Self {
            book,
            strict,
            pending: Vec::new(),
        })
    }

    fn matches(&self, other: &Self) -> bool {
        self.book.matches(&other.book)
    }

    fn freeze(&mut self, symbol: &str, long: bool, change: f64) {
        let side = sign(long);
        if self.book.freeze(symbol, side, change) {
            return;
        }
        if let Some(i) = self
            .pending
            .iter()
            .position(|(s, d, _)| s == symbol && *d == side)
        {
            self.pending[i].2 += change;
            if self.pending[i].2 == 0. {
                self.pending.swap_remove(i);
            }
        } else {
            self.pending.push((symbol.to_owned(), side, change));
        }
    }

    #[pyo3(signature = (symbol, long, fill, opening, today, unit=None))]
    fn apply(
        &mut self,
        symbol: &str,
        long: bool,
        fill: (f64, f64),
        opening: bool,
        today: Option<f64>,
        unit: Option<f64>,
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
        let side = sign(long);
        let offset = if opening {
            Offset::Open { today: true }
        } else if let Some(today) = today {
            Offset::Close { today }
        } else {
            Offset::AutoClose {
                strict: self.strict,
            }
        };
        if !self.book.apply(symbol, side, qty, price, offset, unit) {
            return false;
        }
        if let Some(i) = self
            .pending
            .iter()
            .position(|(s, d, _)| s == symbol && *d == side)
        {
            let (_, _, change) = self.pending.swap_remove(i);
            self.book.freeze(symbol, side, change);
        }
        true
    }

    fn positions(&self) -> Vec<PositionRow<'_>> {
        self.book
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
            .collect()
    }

    fn mark(
        &self,
        quotes: HashMap<String, QuoteRow>,
    ) -> (Option<f64>, Vec<Marked<'_>>, bool, bool) {
        let mut rows = Vec::with_capacity(self.book.legs.len());
        let mut expired = false;
        let mut projected = !self.pending.is_empty();
        let totals = self.book.mark(
            |leg| {
                let &(price, unit, closed, valid) = quotes
                    .get(&leg.symbol)
                    .unwrap_or(&(None, None, false, true));
                leg.data.quote(price, unit, closed, valid)
            },
            |leg, mark| {
                let p = &leg.position;
                let data = &leg.data;
                expired |= !mark.valid;
                projected |= data.frozen_change != 0.;
                if p.qty == 0. {
                    return;
                }
                let frozen = data.frozen_volume().max(0.);
                rows.push((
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
                ));
            },
        );
        (totals.equity, rows, expired, projected)
    }
}
