use axile_core::runtime::catalog::InstrumentRules as Rules;
use pyo3::prelude::*;
#[derive(Clone)]
#[pyclass(frozen, from_py_object, module = "axile.shared._native._trading")]
pub struct InstrumentRules(Rules);
#[pymethods]
impl InstrumentRules {
    fn _snapshot_json(&self) -> PyResult<String> {
        serde_json::to_string(&self.0)
            .map_err(|e| pyo3::exceptions::PyValueError::new_err(e.to_string()))
    }

    #[getter]
    fn tick(&self) -> Option<f64> {
        self.0.tick
    }
    #[getter]
    fn multiplier(&self) -> f64 {
        self.0.multiplier
    }
    #[getter]
    fn quantity_step(&self) -> Option<f64> {
        self.0.quantity_step
    }
    #[getter]
    fn min_quantity(&self) -> Option<f64> {
        self.0.min_quantity
    }
    #[getter]
    fn min_notional(&self) -> Option<f64> {
        self.0.min_notional
    }
    #[getter]
    fn quote_asset(&self) -> Option<String> {
        self.0.quote_asset.clone()
    }
    #[new]
    #[pyo3(signature=(*, tick, multiplier=1., quantity_step=None, min_quantity=None, min_notional=None, quote_asset=None))]
    fn new(
        tick: Option<f64>,
        multiplier: f64,
        quantity_step: Option<f64>,
        min_quantity: Option<f64>,
        min_notional: Option<f64>,
        quote_asset: Option<String>,
    ) -> Self {
        Self(Rules {
            tick,
            multiplier,
            quantity_step,
            min_quantity,
            min_notional,
            quote_asset,
        })
    }
}
