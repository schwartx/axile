//! 主进程、账户和 Python SDK 共用同一个合约消息。扩展字段只在构造时编码。
use crate::{input::Input, pb::Instrument};
use axile_storage::python::json_to_py;
use pyo3::{
    exceptions::PyValueError,
    prelude::*,
    types::{PyDict, PyMapping, PyMappingProxy},
};
use serde::Deserialize;
use serde_json::{json, Value};

fn invalid(error: impl std::fmt::Display) -> PyErr {
    PyValueError::new_err(error.to_string())
}

impl Instrument {
    pub(crate) fn current(&self, date: &str) -> bool {
        self.expiry.is_empty() || self.expiry.as_str() >= date
    }

    fn valid_specs(&self, required: bool) -> bool {
        [self.multiplier, self.tick]
            .into_iter()
            .all(|v| v.map_or(!required, |n| n.is_finite() && n > 0.))
    }

    pub(crate) fn validate_at(&self, date: &str, required: bool) -> Result<(), String> {
        if !matches!(
            self.exchange.as_str(),
            "CFFEX" | "SHFE" | "DCE" | "CZCE" | "INE" | "GFEX"
        ) || self.symbol.is_empty()
            || !matches!(self.kind.as_str(), "FUTURE" | "OPTION")
        {
            return Err(format!("无效合约标识或类型: {}", self.key()));
        }
        if !self.valid_specs(required) {
            return Err(format!("合约基础规格缺失: {}", self.key()));
        }
        if !self.current(date) {
            return Err(format!("合约已下市: {}", self.key()));
        }
        Ok(())
    }

    pub(crate) fn wire(&self) -> serde_json::Result<Value> {
        let extra: Value = serde_json::from_slice(&self.extra_json)?;
        Ok(
            json!({"exchange":self.exchange,"symbol":self.symbol,"kind":self.kind,"multiplier":self.multiplier,
            "tick":self.tick,"expiry":self.expiry,"extra":extra}),
        )
    }

    fn date(&self, py: Python<'_>) -> PyResult<String> {
        if self.expiry.is_empty() {
            return Ok(String::new());
        }
        py.import("axile.shared.instrument_catalog_records")?
            .call_method0("catalog_date")?
            .extract()
    }
}

#[pymethods]
impl Instrument {
    #[new]
    #[pyo3(signature=(exchange, symbol, kind="FUTURE", multiplier=None, tick=None, expiry="", extra=None))]
    fn new(
        exchange: String,
        symbol: String,
        kind: &str,
        multiplier: Option<f64>,
        tick: Option<f64>,
        expiry: &str,
        extra: Option<&Bound<'_, PyMapping>>,
    ) -> PyResult<Self> {
        let extra_json = match extra {
            None => b"{}".to_vec(),
            Some(fields) => {
                let dict = match fields.cast::<PyDict>() {
                    Ok(dict) => dict.clone(),
                    Err(_) => {
                        let dict = PyDict::new(fields.py());
                        dict.update(fields)?;
                        dict
                    }
                };
                let value = Value::deserialize(Input(dict.into_any())).map_err(invalid)?;
                serde_json::to_vec(&value).map_err(invalid)?
            }
        };
        Ok(Self {
            exchange,
            symbol,
            kind: kind.into(),
            multiplier,
            tick,
            expiry: expiry.into(),
            extra_json,
        })
    }

    #[getter]
    pub(crate) fn key(&self) -> String {
        format!("{}.{}", self.exchange, self.symbol)
    }

    #[getter(has_specs)]
    pub(crate) fn specs(&self) -> bool {
        self.valid_specs(true)
    }

    #[getter]
    fn extra<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyMappingProxy>> {
        let fields = json_to_py(
            py,
            &serde_json::from_slice(&self.extra_json).map_err(invalid)?,
        )?;
        Ok(PyMappingProxy::new(
            py,
            fields.bind(py).cast::<PyMapping>()?,
        ))
    }

    fn expired(&self, py: Python<'_>) -> PyResult<bool> {
        Ok(!self.current(&self.date(py)?))
    }

    #[pyo3(signature=(*, require_specs=false))]
    fn validate(&self, py: Python<'_>, require_specs: bool) -> PyResult<()> {
        self.validate_at(&self.date(py)?, require_specs)
            .map_err(PyValueError::new_err)
    }

    #[pyo3(name = "wire")]
    fn py_wire(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        json_to_py(py, &self.wire().map_err(invalid)?)
    }
}
