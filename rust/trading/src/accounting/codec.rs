//! 账本快照只读取原生字段；公开枚举和模型由 Python 在返回边界装配。
use super::facts::PyOrder;
use axile_accounting::assets::{Conversion, Index};
use pyo3::{
    exceptions::PyValueError,
    prelude::*,
    types::{PyDict, PyList, PyTuple},
};

pub(super) fn observed(py: Python<'_>, time: Option<String>) -> PyResult<String> {
    if let Some(time) = time {
        return Ok(time);
    }
    let us = py
        .get_type::<PyOrder>()
        .getattr("_clock_us")?
        .call0()?
        .extract()?;
    axile_storage::utc_observation(us).map_err(PyValueError::new_err)
}

#[pyfunction]
pub(super) fn index_row(index: &Bound<'_, PyAny>) -> PyResult<Index> {
    Ok((
        index.get_item("symbol")?.extract()?,
        index.get_item("index")?.extract()?,
        index.get_item("ask_rate")?.extract()?,
        index.get_item("time_ms")?.extract()?,
        index.get_item("received_at")?.extract()?,
        index.get_item("source")?.extract()?,
        index.get_item("valuation_type")?.extract()?,
        index.get_item("assumed_at")?.extract()?,
    ))
}

pub(super) fn index_dict<'py>(py: Python<'py>, row: &Index) -> PyResult<Bound<'py, PyDict>> {
    let out = PyDict::new(py);
    out.set_item("symbol", &row.0)?;
    out.set_item("index", row.1)?;
    out.set_item("ask_rate", row.2)?;
    out.set_item("time_ms", row.3)?;
    out.set_item("received_at", row.4)?;
    out.set_item("source", &row.5)?;
    out.set_item("valuation_type", &row.6)?;
    out.set_item("assumed_at", row.7)?;
    Ok(out)
}

#[pyfunction]
pub(super) fn conversion(value: Option<&Bound<'_, PyAny>>) -> PyResult<Option<Conversion>> {
    let Some(value) = value else { return Ok(None) };
    let currency: String = value.getattr("value_currency")?.extract()?;
    let reference = value.getattr("reference")?;
    let indices = if reference.is_truthy()? {
        let base = if reference.contains("base_index")? {
            reference.get_item("base_index")?
        } else {
            reference.get_item(format!("{}_index", currency.to_lowercase()))?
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
        value.getattr("price_currency")?.extract()?,
        currency,
        value.getattr("rate")?.extract()?,
        indices,
    )))
}

#[pyfunction]
pub(super) fn decode_index(py: Python<'_>, row: Index) -> PyResult<Py<PyDict>> {
    Ok(index_dict(py, &row)?.unbind())
}

#[pyfunction]
pub(super) fn _decode_conversion(
    py: Python<'_>,
    value: Option<Conversion>,
) -> PyResult<Option<Py<PyDict>>> {
    evidence(py, &value)
}

pub(super) fn evidence(py: Python<'_>, value: &Option<Conversion>) -> PyResult<Option<Py<PyDict>>> {
    let Some((price, currency, rate, indices)) = value else {
        return Ok(None);
    };
    let reference = PyDict::new(py);
    if let Some((quote, base, generation)) = indices {
        reference.set_item("quote_index", index_dict(py, quote)?)?;
        reference.set_item("base_index", index_dict(py, base)?)?;
        reference.set_item("generation", generation)?;
    }
    let out = PyDict::new(py);
    out.set_item("price_currency", price)?;
    out.set_item("value_currency", currency)?;
    out.set_item("rate", rate)?;
    out.set_item("reference", reference)?;
    Ok(Some(out.unbind()))
}

// 合约状态由字典、列表、元组和标量组成，保留同一状态中共享的容器。
pub(super) fn copy_dict(value: &Bound<'_, PyDict>) -> PyResult<Py<PyDict>> {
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
