use axile_core::{
    instrument::{products, unique},
    pb,
};
use axile_storage::python::json_to_py;
use pyo3::{exceptions::PyValueError, prelude::*};
#[derive(Clone, PartialEq)]
#[pyclass(frozen, eq, from_py_object, module = "axile.shared._native")]
pub struct Instrument(pub pb::Instrument);
#[pyfunction]
pub(crate) fn catalog_products(py: Python<'_>) -> PyResult<Py<PyAny>> {
    json_to_py(py, &products())
}

#[pymethods]
impl Instrument {
    fn _snapshot_json(&self) -> PyResult<String> {
        serde_json::to_string(&self.0).map_err(|e| PyValueError::new_err(e.to_string()))
    }

    // 独立行情与连接检测只解析 SDK 返回的在市代码，不构造缺少规格的合约。
    #[staticmethod]
    fn resolve_keys(symbols: Vec<String>, keys: Vec<String>) -> PyResult<Vec<String>> {
        symbols
            .into_iter()
            .map(|symbol| {
                let matches = keys.iter().filter(|k| {
                    **k == symbol || k.split_once('.').is_some_and(|(_, local)| local == symbol)
                });
                unique(&symbol, matches)
                    .map_err(PyValueError::new_err)?
                    .cloned()
                    .ok_or_else(|| PyValueError::new_err(format!("合约资料不存在: {symbol}")))
            })
            .collect()
    }

    #[getter]
    fn exchange(&self) -> &str {
        &self.0.exchange
    }
    #[getter]
    fn symbol(&self) -> &str {
        &self.0.symbol
    }
    #[getter]
    fn kind(&self) -> &str {
        &self.0.kind
    }
    #[getter]
    fn multiplier(&self) -> &f64 {
        &self.0.multiplier
    }
    #[getter]
    fn tick(&self) -> &f64 {
        &self.0.tick
    }
    #[getter]
    fn product(&self) -> &str {
        &self.0.product
    }
    #[getter]
    fn underlying(&self) -> &str {
        &self.0.underlying
    }
    #[getter]
    fn strike(&self) -> &Option<f64> {
        &self.0.strike
    }
    #[getter]
    fn option_type(&self) -> &str {
        &self.0.option_type
    }
    #[new]
    #[pyo3(signature=(exchange,symbol,kind,multiplier,tick,expiry="",*,product="",underlying="",strike=None,option_type="",min_limit=None,max_limit=None,min_market=None,max_market=None,open_min_limit=None,open_max_limit=None,open_min_market=None,open_max_market=None))]
    fn new(
        exchange: String,
        symbol: String,
        kind: &str,
        multiplier: f64,
        tick: f64,
        expiry: &str,
        product: &str,
        underlying: &str,
        strike: Option<f64>,
        option_type: &str,
        min_limit: Option<i32>,
        max_limit: Option<i32>,
        min_market: Option<i32>,
        max_market: Option<i32>,
        open_min_limit: Option<i32>,
        open_max_limit: Option<i32>,
        open_min_market: Option<i32>,
        open_max_market: Option<i32>,
    ) -> Self {
        Self(pb::Instrument {
            exchange,
            symbol,
            kind: kind.into(),
            multiplier,
            tick,
            expiry: expiry.into(),
            product: product.into(),
            underlying: underlying.into(),
            strike,
            option_type: option_type.into(),
            min_limit,
            max_limit,
            min_market,
            max_market,
            open_min_limit,
            open_max_limit,
            open_min_market,
            open_max_market,
            ..Default::default()
        })
    }
    #[getter]
    fn get_key(&self) -> String {
        self.0.key()
    }
}
