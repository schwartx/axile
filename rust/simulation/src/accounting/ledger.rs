//! 账户级 PyO3 边界。每个调用方持有独立实例，不保留 Python 对象。
use axile_accounting::{
    Account, AccountLedger, Holding, Leg, LiveLedger, Mark, Market, Offset, Snapshot, Status,
};
use pyo3::{
    exceptions::PyValueError,
    prelude::*,
    types::{PyDict, PyList},
};

#[pyclass(name = "AccountLedger", module = "axile.server._native._simulation")]
pub(super) struct PyLedger(Account);

type Key = (String, String);
type WalletRow = (String, Option<bool>, f64, f64, f64);
type SnapshotRow = (
    String,
    bool,
    f64,
    Option<f64>,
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
        if !(qty > 0. && qty.is_finite() && today.is_none_or(|n| n >= 0. && n <= qty)) {
            return Err(PyValueError::new_err("合约持仓数量或今仓无效"));
        }
        book.restore(
            symbol,
            sign(long),
            Snapshot {
                qty,
                today: today.unwrap_or_default(),
                cost,
                previous_settlement,
                price,
                profit,
            },
            unit,
            frozen,
            expired,
        );
        if today.is_none() {
            book.legs.last_mut().unwrap().position.today = None;
        }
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
    fn new() -> Self {
        Self(Account::default())
    }

    /// 整份 REST 快照带资金；用户流只替换变化行，不给可用资金补猜测值。
    fn sync_wallet(
        &mut self,
        balance: f64,
        rows: Vec<WalletRow>,
        cash: Option<(f64, f64)>,
    ) -> PyResult<()> {
        if self.0.execution.is_some()
            || !balance.is_finite()
            || cash.is_some_and(|(total, available)| !total.is_finite() || !available.is_finite())
            || rows.iter().any(|(_, _, amount, price, rate)| {
                !amount.is_finite()
                    || !rate.is_finite()
                    || *rate < 0.
                    || (*amount != 0. && (!price.is_finite() || *price <= 0.))
            })
        {
            return Err(PyValueError::new_err("钱包观测无效或与当前执行冲突"));
        }
        if let Some((total, available)) = cash {
            self.0.sync_absolute(
                AccountLedger::new(total, Vec::with_capacity(rows.len())),
                available,
            );
        } else if !self.valid() {
            return Err(PyValueError::new_err("钱包尚未同步"));
        }
        self.0.live.as_mut().unwrap().update_wallet(balance, rows);
        self.0.revision += 1;
        Ok(())
    }

    #[pyo3(signature = (cash, rows, *, traded=None, execution=None))]
    fn sync(
        &mut self,
        cash: (f64, f64),
        rows: &Bound<'_, PyList>,
        traded: Option<f64>,
        execution: Option<String>,
    ) -> PyResult<bool> {
        Ok(self
            .0
            .sync(snapshot(cash.0, rows)?, cash.1, traded, execution))
    }

    fn sync_absolute(&mut self, cash: (f64, f64), rows: &Bound<'_, PyList>) -> PyResult<()> {
        if self.0.execution.is_some() || !cash.0.is_finite() || !cash.1.is_finite() {
            return Err(PyValueError::new_err("资金观测无效或与当前执行冲突"));
        }
        self.0.sync_absolute(snapshot(cash.0, rows)?, cash.1);
        Ok(())
    }

    #[setter]
    fn set_cash(&mut self, cash: (f64, f64)) -> PyResult<()> {
        let live = self
            .0
            .live
            .as_mut()
            .ok_or_else(|| PyValueError::new_err("账户持仓尚未初始化"))?;
        live.cash = cash;
        self.0.revision += 1;
        Ok(())
    }

    #[getter]
    fn cash(&self) -> Option<(f64, f64)> {
        self.0.live.as_ref().map(|live| live.cash)
    }

    #[getter]
    fn revision(&self) -> u64 {
        self.0.revision
    }

    #[getter]
    fn execution(&self) -> Option<&str> {
        self.0.execution.as_deref()
    }

    fn end_execution(&mut self) {
        self.0.end_execution();
    }

    fn invalidate(&mut self) {
        self.0.invalidate();
    }

    #[getter]
    fn valid(&self) -> bool {
        self.0.live.is_some() && !self.0.invalid
    }

    #[getter]
    fn settled(&self) -> bool {
        self.0.settled(None)
    }

    #[getter]
    fn waiting(&self) -> bool {
        self.0.live.as_ref().is_some_and(LiveLedger::waiting)
    }

    #[getter]
    fn reconciling(&self) -> bool {
        self.0.live.as_ref().is_some_and(|live| live.reconciling)
    }

    fn order_ready(&self, key: Key) -> bool {
        self.0.order_ready(&key)
    }

    fn replacement(&self, key: Key) -> Option<(f64, f64)> {
        self.0.replacement(&key)
    }

    fn submit(&mut self, key: Key, volume: f64, parent: Option<(String, f64)>) -> bool {
        self.0.submit(key, volume, parent)
    }

    fn not_sent(&mut self, key: Key, parent: Option<String>) {
        self.0.not_sent(key, parent);
    }

    #[pyo3(signature = (key, volume, filled, terminal, canceled, closing, *, queried=false))]
    #[allow(clippy::too_many_arguments)]
    fn order(
        &mut self,
        key: Key,
        volume: f64,
        filled: f64,
        terminal: bool,
        canceled: bool,
        closing: Option<bool>,
        queried: bool,
    ) -> bool {
        let status = if canceled {
            Status::Canceled
        } else if terminal {
            Status::Closed
        } else {
            Status::Active
        };
        self.0
            .order(key, volume, filled, status, closing.map(sign), queried)
    }

    fn forget_order(&mut self, key: Key) {
        self.0.forget_order(&key);
    }

    fn trade(
        &mut self,
        key: Key,
        identity: (String, String),
        fill: (f64, f64),
        side: Option<(bool, bool, Option<f64>)>,
        unit: Option<f64>,
    ) -> bool {
        let side = side.map(|(long, opening, today)| {
            let offset = if opening {
                Offset::Open { today: true }
            } else if let Some(today) = today {
                Offset::Close { today }
            } else {
                Offset::AutoClose {
                    strict: self.0.execution.is_some(),
                }
            };
            (sign(long), offset)
        });
        self.0.trade(key, identity, fill, side, unit)
    }

    #[getter]
    fn symbols(&self) -> Vec<&str> {
        self.0
            .live
            .iter()
            .flat_map(|live| live.book().legs.iter().map(|leg| leg.symbol.as_str()))
            .collect()
    }

    /// 品种线程只等本品种的回报，阶段收尾要求整个账户对齐。
    #[pyo3(signature = (symbol=None))]
    fn positions(&self, symbol: Option<&str>) -> Option<Vec<PositionRow<'_>>> {
        if !self.valid() || self.reconciling() || !self.0.settled(symbol) {
            return None;
        }
        Some(
            self.0
                .live
                .as_ref()?
                .book()
                .legs
                .iter()
                .filter(|leg| leg.position.qty > 0.)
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
                .collect(),
        )
    }

    fn mark_updates(&mut self, quotes: &Bound<'_, PyDict>) -> PyResult<Updates<'_>> {
        let live = self
            .0
            .live
            .as_mut()
            .ok_or_else(|| PyValueError::new_err("账户持仓尚未初始化"))?;
        for (symbol, row) in quotes {
            let (price, unit, closed, valid): QuoteRow = row.extract()?;
            live.update(
                symbol.extract()?,
                Market {
                    price,
                    unit,
                    closed,
                    valid,
                },
            );
        }
        let mut rows = Vec::with_capacity(quotes.len());
        let (equity, expired, projected) =
            live.mark(|index, leg, mark| rows.push((index, marked(leg, mark))));
        Ok((equity, rows, expired, projected))
    }
}
