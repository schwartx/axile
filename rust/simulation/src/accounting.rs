//! 渠道既可持有完整的账户账本，也可单独使用合约持仓和权益求和。
mod ledger;
mod reports;
use axile_accounting::{notional, Position, Snapshot};
use pyo3::prelude::*;

#[pyclass(module = "axile.server._native._simulation")]
struct ContractPosition {
    position: Position,
    sign: i8,
}

type Mark = (
    Option<f64>,
    Option<f64>,
    Option<f64>,
    Option<f64>,
    Option<f64>,
);

#[pymethods]
impl ContractPosition {
    #[new]
    #[pyo3(signature = (long, qty=0., today=0., cost=None, previous=None, price=None, profit=None))]
    fn new(
        long: bool,
        qty: f64,
        today: f64,
        cost: Option<f64>,
        previous: Option<f64>,
        price: Option<f64>,
        profit: Option<f64>,
    ) -> Self {
        let sign = if long { 1 } else { -1 };
        let position = if qty == 0. {
            Position::from_average(0., 0., 0., None)
        } else {
            Position::from_snapshot(
                Snapshot {
                    qty,
                    today,
                    cost,
                    previous_settlement: previous,
                    price,
                    profit,
                },
                sign,
            )
        };
        Self { position, sign }
    }

    #[getter]
    fn volume(&self) -> f64 {
        self.position.qty
    }

    #[getter]
    fn today(&self) -> Option<f64> {
        self.position.today
    }

    #[getter]
    fn has_reference(&self) -> bool {
        self.position.has_reference()
    }

    fn cost(&self, unit: Option<f64>) -> Option<f64> {
        self.position.cost(unit)
    }

    fn open(&mut self, qty: f64, price: f64) {
        self.position.open(qty, price, true);
    }

    fn close(&mut self, qty: f64, price: f64, today: Option<f64>) -> bool {
        self.position.close(qty, price, today)
    }

    fn mark(&self, price: Option<f64>, unit: Option<f64>) -> Mark {
        let p = &self.position;
        let value = price.zip(unit).map(|(v, u)| notional(p.qty, v, u));
        let daily = price
            .zip(unit)
            .and_then(|(v, u)| p.unrealized(self.sign, v, u));
        let mark = if p.qty == 0. { Some(0.) } else { price };
        let delta = mark.zip(unit).and_then(|(v, u)| p.change(self.sign, v, u));
        (value, p.cost(unit), p.average(unit), daily, delta)
    }
}

#[pyfunction]
fn equity(balance: f64, changes: &Bound<'_, pyo3::types::PyList>) -> PyResult<Option<f64>> {
    let mut sum = 0.;
    for value in changes.iter() {
        let Some(change) = value.extract::<Option<f64>>()? else {
            return Ok(None);
        };
        sum += change;
    }
    Ok(axile_accounting::equity(balance, sum))
}

pub fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<ledger::PyLedger>()?;
    m.add_class::<reports::Reports>()?;
    m.add_class::<ContractPosition>()?;
    m.add_function(wrap_pyfunction!(equity, m)?)
}
