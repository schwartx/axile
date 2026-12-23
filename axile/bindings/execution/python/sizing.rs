//! 组合脚本按权重试算，使用执行引擎的定量规则和当前账本。
use crate::bindings::{
    broker::QuoteUse,
    codec::{self, member, payload},
    execution::{
        output::{sizing_reason, sizing_row},
        pricing::{Price, Pricing, Quotes},
    },
    ledger::{assets::PyAssets, error},
    price::PriceData,
    Account,
};
use axile_accounting::{assets::Conversion, sizing::Sizing};
use pyo3::{exceptions::PyValueError, prelude::*, types::PyDict};
use serde_json::{json, Value};

#[pyclass(module = "axile.shared._native._trading")]
pub(crate) struct TargetSizingDecision {
    sizing: Sizing,
    #[pyo3(get, set)]
    symbol: String,
    #[pyo3(get, set)]
    status: Py<PyAny>,
    #[pyo3(get, set)]
    value_conversion: Option<Py<PyAny>>,
    reason: Option<String>,
}

impl TargetSizingDecision {
    pub(in crate::bindings) fn payload(&self, py: Python<'_>) -> PyResult<Value> {
        let mut row = sizing_row(&self.symbol, &self.sizing, None, "");
        row["status"] = payload(self.status.bind(py))?;
        row["reason_code"] = self.reason_code().into();
        if let Some(conversion) = &self.value_conversion {
            row["value_conversion"] = payload(conversion.bind(py))?;
        }
        Ok(row)
    }

    fn from_sizing(
        py: Python<'_>,
        symbol: &str,
        sizing: Sizing,
        conversion: Option<&Conversion>,
        broker: &str,
    ) -> PyResult<Self> {
        let status = if sizing.values.2.is_some() {
            "SIZED"
        } else {
            "UNAVAILABLE"
        };
        let value_conversion = if sizing.values.2.is_some() {
            codec::evidence(py, conversion)?.map(Py::into_any)
        } else {
            None
        };
        let reason = match sizing_reason(broker, sizing.values.8) {
            std::borrow::Cow::Owned(code) => Some(code),
            _ => None,
        };
        Ok(Self {
            sizing,
            symbol: symbol.to_owned(),
            status: member(py, "TargetSizingStatus", status)?.unbind(),
            value_conversion,
            reason,
        })
    }
}

// Python dataclass 的初始化和字段修改直接写入同一份 Sizing。
macro_rules! sizing_fields {
    ($($name:ident, $setter:ident: $ty:ty = $field:ident $(.$index:tt)?;)*) => {
        #[pymethods]
        impl TargetSizingDecision {
            #[new]
            #[pyo3(signature=(**_kwargs))]
            fn new(py: Python<'_>, _kwargs: Option<&Bound<'_, pyo3::types::PyDict>>) -> Self {
                Self {
                    sizing: Sizing {
                        mode: String::new(), weight: 0., price: None, multiplier: None,
                        minimum: None, values: Default::default(),
                    },
                    symbol: String::new(), status: py.None(), value_conversion: None, reason: None,
                }
            }
            #[getter]
            fn reason_code(&self) -> &str {
                self.reason.as_deref().unwrap_or(self.sizing.values.8)
            }
            #[setter]
            fn set_reason_code(&mut self, value: String) {
                self.reason = Some(value);
            }
            $(
                #[getter]
                fn $name(&self) -> &$ty { &self.sizing.$field $(.$index)? }
                #[setter]
                fn $setter(&mut self, value: $ty) { self.sizing.$field $(.$index)? = value; }
            )*
        }
    };
}

sizing_fields! {
    sizing_mode, set_sizing_mode: String = mode;
    account_weight, set_account_weight: f64 = weight;
    reference_price, set_reference_price: Option<f64> = price;
    unit_multiplier, set_unit_multiplier: Option<f64> = multiplier;
    min_quantity, set_min_quantity: Option<f64> = minimum;
    equity, set_equity: f64 = values.0;
    raw_quantity, set_raw_quantity: Option<f64> = values.1;
    target_quantity, set_target_quantity: Option<f64> = values.2;
    current_quantity, set_current_quantity: Option<f64> = values.3;
    quantity_step, set_quantity_step: Option<f64> = values.4;
    unit_notional, set_unit_notional: Option<f64> = values.5;
    target_notional, set_target_notional: Option<f64> = values.6;
    min_notional, set_min_notional: Option<f64> = values.7;
}

pub(in crate::bindings) fn size_weights<'py>(
    py: Python<'py>,
    account: &Account,
    weights: &Bound<'py, PyDict>,
    assets: &PyAssets,
    cache: &Bound<'py, PyDict>,
    reference: bool,
) -> PyResult<Bound<'py, PyDict>> {
    let broker = account.broker().map_err(crate::bindings::error::to_py)?;
    let rows = weights
        .iter()
        .map(|(symbol, weight)| Ok((symbol.extract::<String>()?, weight.extract::<f64>()?)))
        .collect::<PyResult<Vec<_>>>()?;
    let instruments = py
        .detach(|| broker.specs(&rows.iter().map(|r| r.0.clone()).collect::<Vec<_>>()))
        .map_err(crate::bindings::error::to_py)?;
    let mut data = Quotes::new();
    let mut pending = Vec::new();
    for (symbol, weight) in &rows {
        if *weight == 0. {
            continue;
        }
        if let Some(tick) = cache.get_item((symbol, reference))? {
            if !tick.is_none() {
                data.insert(symbol.clone(), tick.extract::<PriceData>()?.0);
            }
        } else {
            pending.push(symbol.as_str());
        }
    }
    if !pending.is_empty() {
        let mut fresh = py
            .detach(|| broker.request_quotes(&pending, QuoteUse::Snapshot, &instruments))
            .map_err(crate::bindings::error::to_py)?;
        for symbol in pending {
            if let Some(mut tick) = fresh.remove(symbol) {
                tick.valuation_reference = reference;
                cache.set_item((symbol, reference), PriceData(tick.clone()))?;
                data.insert(symbol.to_owned(), tick);
            } else {
                cache.set_item((symbol, reference), py.None())?;
            }
        }
    }
    let mut inputs = Vec::new();
    let empty = json!({});
    let pricing = py
        .detach(|| {
            Pricing::new(
                account,
                &assets.row,
                rows.iter().map(|r| (r.0.as_str(), r.1)),
                &data,
            )
        })
        .map_err(crate::bindings::error::to_py)?;
    for (symbol, weight) in rows {
        let tick = data.remove(&symbol);
        let instrument = instruments.get(&symbol);
        match pricing
            .price(&symbol, weight, &empty, instrument, tick.as_ref(), None)
            .map_err(crate::bindings::error::to_py)?
        {
            Price::Ready(spec, conversion, _) => inputs.push((symbol, weight, spec, conversion)),
            Price::Rejected(row, _) => {
                return Err(PyValueError::new_err(format!(
                    "{symbol} 无法换算账户权重，{}",
                    sizing_reason(account.plugin.id(), row.values.8)
                )))
            }
        }
    }
    let rows = {
        let book = account.ledger.lock();
        let planning = book.planning(inputs.iter().map(|row| row.0.as_str()));
        inputs
            .iter()
            .map(|(symbol, weight, spec, _)| planning.preview(symbol, *weight, spec).map_err(error))
            .collect::<PyResult<Vec<_>>>()?
    };
    let out = PyDict::new(py);
    for ((symbol, _, _, conversion), size) in inputs.iter().zip(rows) {
        out.set_item(
            symbol,
            TargetSizingDecision::from_sizing(
                py,
                symbol,
                size,
                conversion.as_deref(),
                account.plugin.id(),
            )?,
        )?;
    }
    Ok(out)
}
