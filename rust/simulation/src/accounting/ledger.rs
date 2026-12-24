//! 账户级 PyO3 边界。每个调用方持有独立实例，不保留 Python 对象。
use axile_accounting::{
    AccountLedger, Holding, Leg, LiveLedger, Mark, Market, Offset, Position, Snapshot,
};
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

    /// 绝对持仓观测。余额已含费用及抵押折扣，浮盈只加一次。
    #[staticmethod]
    fn from_wallet(balance: f64, rows: &Bound<'_, PyList>) -> PyResult<Self> {
        let mut legs = Vec::with_capacity(rows.len());
        for row in rows {
            let (symbol, long, qty, entry, rate): (String, bool, f64, f64, f64) = row.extract()?;
            legs.push(Leg {
                symbol,
                sign: sign(long),
                position: Position::from_average(qty, 0., entry, None),
                data: Holding {
                    unit: Some(1.),
                    wallet_rate: Some(rate),
                    ..Holding::default()
                },
            });
        }
        Ok(Self {
            live: LiveLedger::new(AccountLedger::new(balance, legs), None),
            strict: false,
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

    fn positions(&self, orders: Vec<OrderRow>) -> Option<Vec<PositionRow<'_>>> {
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
        Some(rows)
    }

    fn mark_updates(&mut self, quotes: &Bound<'_, PyDict>) -> PyResult<Updates<'_>> {
        for (symbol, row) in quotes {
            // 保留原四字段接口；CTP 额外区分仅供计算货值的跨日参考价。
            let (price, unit, closed, valid, notional_only) = if row.len()? == 5 {
                row.extract()?
            } else {
                let (price, unit, closed, valid): QuoteRow = row.extract()?;
                (price, unit, closed, valid, false)
            };
            self.live.update(
                symbol.extract()?,
                Market {
                    price,
                    unit,
                    closed,
                    valid,
                    notional_only,
                },
            );
        }
        let mut rows = Vec::with_capacity(quotes.len());
        let (equity, expired, projected) = self
            .live
            .mark(|index, leg, mark| rows.push((index, marked(leg, mark))));
        Ok((equity, rows, expired, projected))
    }
}
