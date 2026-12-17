//! 盘口与来源时间属于同一次观测。渠道更正时间、补齐字段时保留原快照。
use super::facts::snapshot;
use pyo3::{exceptions::PyValueError, prelude::*, types::PyDict};
use std::sync::Arc;

type Levels = Vec<(f64, f64)>;

fn valid_side(side: &Levels, descending: bool) -> bool {
    side.first().is_some_and(|(_, q)| *q > 0.)
        && side
            .iter()
            .all(|(p, q)| p.is_finite() && q.is_finite() && *p > 0. && *q >= 0.)
        && side.windows(2).all(|pair| {
            if descending {
                pair[0].0 > pair[1].0
            } else {
                pair[0].0 < pair[1].0
            }
        })
}

fn valid(bids: &Levels, asks: &Levels) -> bool {
    valid_side(bids, true) && valid_side(asks, false) && bids[0].0 <= asks[0].0
}

#[pyclass(frozen, name = "PriceData", module = "axile.server._native._trading")]
pub(super) struct PyPrice {
    row: Arc<(String, f64, Levels, Levels, f64, f64)>,
    #[pyo3(get)]
    timestamp: i64,
    #[pyo3(get)]
    update_time: String,
    extra: Py<PyDict>,
}

snapshot! { PyPrice {
    symbol: str = (0),
    last_price: f64 = (1),
    bids: Levels = (2),
    asks: Levels = (3),
    volume: f64 = (4),
    turnover: f64 = (5),
} [timestamp, update_time, extra]
    #[new]
    #[allow(clippy::too_many_arguments)]
    #[pyo3(signature=(*, symbol, last_price, bids, asks, volume, timestamp, update_time, turnover=0., extra=None))]
    fn new(
        py: Python<'_>,
        symbol: String,
        last_price: f64,
        bids: Levels,
        asks: Levels,
        volume: f64,
        timestamp: i64,
        update_time: String,
        turnover: f64,
        extra: Option<&Bound<'_, PyDict>>,
    ) -> PyResult<Self> {
        Ok(Self {
            row: Arc::new((symbol, last_price, bids, asks, volume, turnover)),
            timestamp,
            update_time,
            extra: super::copy_fields(py, extra)?,
        })
    }
    #[getter]
    fn extra(&self, py: Python<'_>) -> PyResult<Py<PyDict>> {
        super::copy_fields(py, Some(self.extra.bind(py)))
    }
    #[pyo3(signature=(*,timestamp=None,update_time=None,**fields))]
    fn updated(
        &self,
        py: Python<'_>,
        timestamp: Option<i64>,
        update_time: Option<String>,
        fields: Option<&Bound<'_, PyDict>>,
    ) -> PyResult<Self> {
        let extra = if let Some(fields) = fields {
            let d = self.extra.bind(py).copy()?;
            for (key, value) in super::copy_fields(py, Some(fields))?.bind(py).iter() {
                d.set_item(key, value)?;
            }
            d.unbind()
        } else {
            self.extra.clone_ref(py)
        };
        Ok(Self {
            row: self.row.clone(),
            timestamp: timestamp.unwrap_or(self.timestamp),
            update_time: update_time.unwrap_or_else(|| self.update_time.clone()),
            extra,
        })
    }
    #[getter]
    fn volume_is_cumulative(&self, py: Python<'_>) -> PyResult<bool> {
        self.extra
            .bind(py)
            .get_item("volume_semantics")?
            .map_or(Ok(false), |v| v.eq("cumulative"))
    }
    #[getter]
    fn known_volume(&self, py: Python<'_>) -> PyResult<Option<f64>> {
        let known = self
            .extra
            .bind(py)
            .get_item("volume_known")?
            .map_or(Ok(true), |v| v.is_truthy())?;
        Ok(known.then_some(self.row.4))
    }
    #[staticmethod]
    fn valid_book(bids: Levels, asks: Levels) -> bool {
        valid(&bids, &asks)
    }
    #[getter]
    fn book_valid(&self) -> bool {
        valid(&self.row.2, &self.row.3)
    }
    fn get_spread(&self) -> Option<f64> {
        Some(self.row.3.first()?.0 - self.row.2.first()?.0)
    }
    fn get_mid_price(&self) -> Option<f64> {
        Some(self.row.2.first()?.0 / 2. + self.row.3.first()?.0 / 2.)
    }
    fn is_valid(&self) -> bool {
        self.book_valid() && self.row.1.is_finite() && self.row.1 > 0. && self.timestamp > 0
    }
    #[getter]
    fn timestamp_datetime<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        py.import("datetime")?
            .getattr("datetime")?
            .call_method1("fromtimestamp", (self.timestamp as f64 / 1000.,))
    }
    fn to_dict(slf: &Bound<'_, Self>) -> PyResult<Py<PyAny>> {
        Ok(slf
            .py()
            .import("axile.common.serialization")?
            .call_method1("to_payload", (slf,))?
            .unbind())
    }
    fn validate(&self) -> PyResult<()> {
        if self
            .row
            .2
            .iter()
            .chain(&self.row.3)
            .any(|(p, q)| !p.is_finite() || !q.is_finite())
        {
            return Err(PyValueError::new_err("盘口价格和数量必须是有限数值"));
        }
        Ok(())
    }
    fn __eq__(&self, py: Python<'_>, other: &Self) -> PyResult<bool> {
        Ok(self.row == other.row
            && self.timestamp == other.timestamp
            && self.update_time == other.update_time
            && self.extra.bind(py).eq(other.extra.bind(py))?)
    }
    fn __repr__(&self) -> String {
        format!(
            "PriceData(symbol={}, last_price={}, timestamp={})",
            self.row.0, self.row.1, self.timestamp
        )
    }
}
