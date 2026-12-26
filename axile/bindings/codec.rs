//! 原生模型与 Python 共用一份实例字段。枚举和时钟在模块初始化时绑定。

use axile_accounting::assets::{Conversion, Index};
use pyo3::{
    exceptions::PyValueError,
    prelude::*,
    types::{PyDict, PyList, PyTuple},
};

type Bindings = (Py<PyAny>, Py<PyAny>, Py<PyDict>);
static BINDINGS: pyo3::sync::PyOnceLock<Bindings> = pyo3::sync::PyOnceLock::new();

#[pyfunction]
pub(super) fn _bind(py: Python<'_>, clock: Py<PyAny>, restore: Py<PyAny>, enums: Py<PyDict>) {
    BINDINGS.get_or_init(py, || (clock, restore, enums));
}

fn bindings(py: Python<'_>) -> &'static Bindings {
    BINDINGS.get(py).expect("原生交易模块尚未初始化")
}

pub(crate) fn member<'py>(py: Python<'py>, name: &str, key: &str) -> PyResult<Bound<'py, PyAny>> {
    bindings(py)
        .2
        .bind(py)
        .as_any()
        .get_item(name)?
        .get_item(key)
}

pub(crate) fn restore(py: Python<'_>) -> &Py<PyAny> {
    &bindings(py).1
}

pub(crate) fn observed(py: Python<'_>, time: Option<String>) -> PyResult<String> {
    if let Some(time) = time {
        return Ok(time);
    }
    axile_storage::utc_observation(time_us(py)?).map_err(PyValueError::new_err)
}

pub(crate) fn time_us(py: Python<'_>) -> PyResult<i64> {
    Ok(match crate::bindings::clock::installed() {
        Some(clock) => clock.time_us(),
        None => bindings(py).0.call0(py)?.extract(py)?,
    })
}

#[pyclass(frozen, get_all, module = "axile.shared._native._trading")]
pub(crate) struct PriceValueConversion {
    price_currency: String,
    value_currency: String,
    rate: f64,
    reference: Py<PyDict>,
}

#[pymethods]
impl PriceValueConversion {
    #[classattr]
    fn __snapshot_fields__() -> (&'static str, &'static str, &'static str, &'static str) {
        ("price_currency", "value_currency", "rate", "reference")
    }

    #[new]
    #[pyo3(signature=(*, price_currency, value_currency, rate, reference=None))]
    fn new(
        py: Python<'_>,
        price_currency: String,
        value_currency: String,
        rate: &Bound<'_, PyAny>,
        reference: Option<Py<PyDict>>,
    ) -> PyResult<Self> {
        if price_currency.is_empty() || value_currency.is_empty() {
            return Err(PyValueError::new_err("价格币种和计价币种不能为空"));
        }
        if rate.is_instance_of::<pyo3::types::PyBool>() {
            return Err(PyValueError::new_err("rate 必须是数字"));
        }
        let rate: f64 = rate.extract()?;
        if !rate.is_finite() || rate <= 0.0 {
            return Err(PyValueError::new_err("rate 必须是有限正数"));
        }
        Ok(Self {
            price_currency,
            value_currency,
            rate,
            reference: reference.unwrap_or_else(|| PyDict::new(py).unbind()),
        })
    }

    fn __eq__(&self, py: Python<'_>, other: &Self) -> PyResult<bool> {
        Ok(self.price_currency == other.price_currency
            && self.value_currency == other.value_currency
            && self.rate == other.rate
            && self.reference.bind(py).eq(other.reference.bind(py))?)
    }

    fn __reduce__<'py>(slf: &Bound<'py, Self>) -> PyResult<Bound<'py, PyTuple>> {
        let py = slf.py();
        let value = slf.get();
        let data = conversion_fields(
            py,
            &value.price_currency,
            &value.value_currency,
            value.rate,
            value.reference.bind(py),
        )?;
        (restore(py), (slf.get_type(), data)).into_pyobject(py)
    }
}

use crate::bindings::ledger::snapshot::INDEX_FIELDS;

#[pyfunction]
pub(crate) fn index_row(index: &Bound<'_, PyAny>) -> PyResult<Index> {
    let fields = INDEX_FIELDS
        .map(|name| index.get_item(name))
        .into_iter()
        .collect::<PyResult<Vec<_>>>()?;
    PyTuple::new(index.py(), fields)?.extract()
}

pub(crate) fn index_dict<'py>(py: Python<'py>, row: &Index) -> PyResult<Bound<'py, PyDict>> {
    use pyo3::types::IntoPyDict;
    INDEX_FIELDS
        .into_iter()
        .zip(row.into_pyobject(py)?.iter())
        .into_py_dict(py)
}

#[pyfunction]
pub(crate) fn conversion(value: Option<&Bound<'_, PyAny>>) -> PyResult<Option<Conversion>> {
    let Some(value) = value else { return Ok(None) };
    let model = value.cast::<PriceValueConversion>()?.get();
    let reference = model.reference.bind(value.py()).as_any();
    let indices = if reference.is_truthy()? {
        let base = if reference.contains("base_index")? {
            reference.get_item("base_index")?
        } else {
            reference.get_item(format!("{}_index", model.value_currency.to_lowercase()))?
        };
        Some((
            index_row(&reference.get_item("quote_index")?)?,
            index_row(&base)?,
            reference.get_item("generation")?.extract()?,
        ))
    } else {
        None
    };
    Ok(Some((
        model.price_currency.clone(),
        model.value_currency.clone(),
        model.rate,
        indices,
    )))
}

#[pyfunction]
pub(super) fn decode_index(py: Python<'_>, row: Index) -> PyResult<Py<PyDict>> {
    Ok(index_dict(py, &row)?.unbind())
}

#[pyfunction]
pub(super) fn decode_conversion(
    py: Python<'_>,
    value: Option<Conversion>,
) -> PyResult<Option<Py<PriceValueConversion>>> {
    evidence(py, value.as_ref())
}

pub(crate) fn evidence(
    py: Python<'_>,
    value: Option<&Conversion>,
) -> PyResult<Option<Py<PriceValueConversion>>> {
    let Some(value) = value else { return Ok(None) };
    Ok(Some(Py::new(
        py,
        PriceValueConversion {
            price_currency: value.0.clone(),
            value_currency: value.1.clone(),
            rate: value.2,
            reference: conversion_reference(py, value)?.unbind(),
        },
    )?))
}

fn conversion_reference<'py>(py: Python<'py>, value: &Conversion) -> PyResult<Bound<'py, PyDict>> {
    let reference = PyDict::new(py);
    if let Some((quote, base, generation)) = &value.3 {
        reference.set_item("quote_index", index_dict(py, quote)?)?;
        reference.set_item("base_index", index_dict(py, base)?)?;
        reference.set_item("generation", generation)?;
    }
    Ok(reference)
}

pub(crate) fn conversion_dict<'py>(
    py: Python<'py>,
    value: &Option<Conversion>,
) -> PyResult<Option<Bound<'py, PyDict>>> {
    let Some(value) = value else { return Ok(None) };
    let reference = conversion_reference(py, value)?;
    conversion_fields(py, &value.0, &value.1, value.2, &reference).map(Some)
}

fn conversion_fields<'py>(
    py: Python<'py>,
    price: &str,
    currency: &str,
    rate: f64,
    reference: &Bound<'py, PyDict>,
) -> PyResult<Bound<'py, PyDict>> {
    let out = PyDict::new(py);
    out.set_item("price_currency", price)?;
    out.set_item("value_currency", currency)?;
    out.set_item("rate", rate)?;
    out.set_item("reference", reference)?;
    Ok(out)
}

// 合约状态由字典、列表、元组和标量组成，保留同一状态中共享的容器。
pub(crate) fn copy_dict(value: &Bound<'_, PyDict>) -> PyResult<Py<PyDict>> {
    let mut memo = std::collections::HashMap::new();
    Ok(copy_item(value.as_any().clone(), &mut memo)?
        .cast_into::<PyDict>()?
        .unbind())
}

fn copy_item<'py>(
    value: Bound<'py, PyAny>,
    memo: &mut std::collections::HashMap<usize, Bound<'py, PyAny>>,
) -> PyResult<Bound<'py, PyAny>> {
    let py = value.py();
    let id = value.as_ptr() as usize;
    if let Some(item) = memo.get(&id) {
        return Ok(item.clone());
    }
    if let Ok(dict) = value.cast::<PyDict>() {
        let out = PyDict::new(py);
        memo.insert(id, out.as_any().clone());
        for (key, item) in dict.iter() {
            out.set_item(key, copy_item(item, memo)?)?;
        }
        return Ok(out.into_any());
    }
    if let Ok(items) = value.cast::<PyList>() {
        let out = PyList::empty(py);
        memo.insert(id, out.as_any().clone());
        for item in items.iter() {
            out.append(copy_item(item, memo)?)?;
        }
        return Ok(out.into_any());
    }
    if let Ok(items) = value.cast::<PyTuple>() {
        let values = items
            .iter()
            .map(|item| copy_item(item, memo))
            .collect::<PyResult<Vec<_>>>()?;
        return Ok(PyTuple::new(py, values)?.into_any());
    }
    Ok(value)
}

use super::{
    ledger::{assets::PyAssets, facts::PyOrder},
    price::PriceData,
};
use serde_json::Value;
// 委托沿用原生记录格式，不经 Python 序列化。
pub(crate) fn payload(obj: &Bound<'_, PyAny>) -> PyResult<Value> {
    use pyo3::types::{PyBool, PyFloat, PyInt, PyString, PyTuple};
    if obj.is_none() {
        return Ok(Value::Null);
    }
    if let Ok(s) = obj.cast::<PyString>() {
        return Ok(Value::String(s.to_string_lossy().into_owned()));
    }
    if let Ok(b) = obj.cast::<PyBool>() {
        return Ok(Value::Bool(b.is_true()));
    }
    if let Ok(f) = obj.cast::<PyFloat>() {
        return Ok(axile_storage::number_value(f.value()));
    }
    if let Ok(n) = obj.cast::<PyInt>() {
        if let Ok(value) = n.extract::<i64>() {
            return Ok(value.into());
        }
        // 超出 i64 的 Python 整数仍需逐位保留。
        return n
            .str()?
            .to_str()?
            .parse::<serde_json::Number>()
            .map(Value::Number)
            .map_err(|e| pyo3::exceptions::PyValueError::new_err(e.to_string()));
    }
    if let Ok(d) = obj.cast::<PyDict>() {
        let mut out = serde_json::Map::with_capacity(d.len());
        for (k, v) in d.iter() {
            out.insert(k.str()?.to_str()?.to_owned(), payload(&v)?);
        }
        return Ok(Value::Object(out));
    }
    if obj.is_instance_of::<PyList>() || obj.is_instance_of::<PyTuple>() {
        return obj
            .try_iter()?
            .map(|item| payload(&item?))
            .collect::<PyResult<Vec<_>>>()
            .map(Value::Array);
    }
    if let Ok(model) = obj.cast::<PriceValueConversion>() {
        let value = model.get();
        return Ok(serde_json::json!({
            "price_currency": value.price_currency,
            "value_currency": value.value_currency,
            "rate": axile_storage::number_value(value.rate),
            "reference": payload(value.reference.bind(obj.py()).as_any())?,
        }));
    }
    if let Ok(decision) = obj.cast::<super::execution::python::sizing::TargetSizingDecision>() {
        return decision.get().payload(obj.py());
    }
    if let Ok(order) = obj.cast::<PyOrder>() {
        let order = order.get();
        return Ok(super::ledger::snapshot::order(
            &order.row,
            order.execution_id.clone(),
        ));
    }
    if let Ok(assets) = obj.cast::<PyAssets>() {
        return assets.get().payload(obj.py());
    }
    if let Ok(price) = obj.cast::<PriceData>() {
        return Ok(price.get().payload());
    }
    if let Ok(position) = obj.cast::<super::ledger::assets::PyPosition>() {
        return Ok(position.get().payload());
    }
    if let Ok(fee) = obj.cast::<super::ledger::assets::PyFee>() {
        return Ok(fee.get().payload());
    }
    if let Ok(trade) = obj.cast::<super::ledger::facts::PyTrade>() {
        return Ok(trade.get().payload());
    }
    Err(pyo3::exceptions::PyTypeError::new_err(
        "无法转换交易扩展字段",
    ))
}
