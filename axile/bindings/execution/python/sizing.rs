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

#[pyclass(frozen, module = "axile.shared._native._trading")]
pub(crate) struct TargetSizingDecision {
    sizing: Sizing,
    #[pyo3(get)]
    symbol: String,
    #[pyo3(get)]
    status: Py<PyAny>,
    #[pyo3(get)]
    value_conversion: Option<Py<codec::PriceValueConversion>>,
    reason: Option<String>,
}

impl TargetSizingDecision {
    pub(in crate::bindings) fn payload(&self, py: Python<'_>) -> PyResult<Value> {
        let mut row = sizing_row(&self.symbol, &self.sizing, None, "");
        row["status"] = payload(self.status.bind(py))?;
        row["reason_code"] = self.reason_code().into();
        if let Some(conversion) = &self.value_conversion {
            row["value_conversion"] = payload(conversion.bind(py).as_any())?;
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
            codec::evidence(py, conversion)?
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

// 组合只读试算结果，导出字段和属性由同一份映射生成。
macro_rules! sizing_fields {
    ($($name:ident: $ty:ty = $field:ident $(.$index:tt)?;)*) => {
        const FIELDS: &[&str] = &[
            "symbol", "status", "reason_code", "value_conversion", $(stringify!($name),)*
        ];

        #[pymethods]
        impl TargetSizingDecision {
            // 反序列化只恢复已有快照，不重新取价或计算数量。
            #[new]
            #[pyo3(signature = (*, symbol, status, reason_code, value_conversion, $($name),*))]
            #[allow(clippy::too_many_arguments)]
            fn new(py: Python<'_>, symbol: String, status: &str, reason_code: String,
                   value_conversion: Option<Py<codec::PriceValueConversion>>, $($name: $ty),*) -> PyResult<Self> {
                let mut sizing = Sizing {
                    mode: String::new(), weight: 0., price: None, multiplier: None,
                    minimum: None, values: Default::default(),
                };
                $(sizing.$field $(.$index)? = $name;)*
                Ok(Self {
                    sizing, symbol, reason: Some(reason_code),
                    status: member(py, "TargetSizingStatus", status)?.unbind(),
                    value_conversion,
                })
            }
            fn __reduce__<'py>(slf: &Bound<'py, Self>) -> PyResult<Bound<'py, pyo3::types::PyTuple>> {
                let py = slf.py();
                let data = PyDict::new(py);
                for &key in FIELDS {
                    data.set_item(key, slf.getattr(key)?)?;
                }
                (codec::restore(py), (slf.get_type(), data)).into_pyobject(py)
            }
            #[classattr]
            fn __snapshot_fields__(py: Python<'_>) -> PyResult<Bound<'_, pyo3::types::PyTuple>> {
                pyo3::types::PyTuple::new(py, FIELDS)
            }
            #[getter]
            fn reason_code(&self) -> &str {
                self.reason.as_deref().unwrap_or(self.sizing.values.8)
            }
            $(
                #[getter]
                fn $name(&self) -> &$ty { &self.sizing.$field $(.$index)? }
            )*
        }
    };
}

sizing_fields! {
    sizing_mode: String = mode;
    account_weight: f64 = weight;
    reference_price: Option<f64> = price;
    unit_multiplier: Option<f64> = multiplier;
    min_quantity: Option<f64> = minimum;
    equity: f64 = values.0;
    raw_quantity: Option<f64> = values.1;
    target_quantity: Option<f64> = values.2;
    current_quantity: Option<f64> = values.3;
    quantity_step: Option<f64> = values.4;
    unit_notional: Option<f64> = values.5;
    target_notional: Option<f64> = values.6;
    min_notional: Option<f64> = values.7;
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
                cache.set_item((symbol, reference), PriceData::from(tick.clone()))?;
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
            .price(
                &symbol,
                weight,
                &empty,
                instrument,
                tick.as_ref(),
                None,
                &empty,
            )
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
