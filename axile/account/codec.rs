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
    bindings(py).2.bind(py).as_any().get_item(name)?.get_item(key)
}

pub(crate) fn restore(py: Python<'_>) -> &Py<PyAny> {
    &bindings(py).1
}

pub(crate) fn observed(py: Python<'_>, time: Option<String>) -> PyResult<String> {
    if let Some(time) = time { return Ok(time); }
    let us = match crate::runtime::clock::installed() {
        Some(clock) => clock.time_us(),
        None => bindings(py).0.call0(py)?.extract(py)?,
    };
    axile_storage::utc_observation(us).map_err(PyValueError::new_err)
}

// Python 调用方使用 dataclass 的初始化签名，Rust 直接写入同一个对象。
macro_rules! model {
    ($name:ident) => {
        #[pyclass(dict, module = "axile.shared._native._trading")]
        pub(crate) struct $name;

        #[pymethods]
        impl $name {
            #[new]
            #[pyo3(signature=(**_kwargs))]
            fn new(_kwargs: Option<&Bound<'_, PyDict>>) -> Self { Self }
            fn __getnewargs__<'py>(&self, py: Python<'py>) -> Bound<'py, PyTuple> { PyTuple::empty(py) }
        }
    };
}
model!(PriceValueConversion);
model!(TargetSizingDecision);
model!(AlgorithmResult);

use crate::runtime::ledger::snapshot::INDEX_FIELDS;

#[pyfunction]
pub(crate) fn index_row(index: &Bound<'_, PyAny>) -> PyResult<Index> {
    let fields = INDEX_FIELDS.map(|name| index.get_item(name)).into_iter().collect::<PyResult<Vec<_>>>()?;
    PyTuple::new(index.py(), fields)?.extract()
}

pub(crate) fn index_dict<'py>(py: Python<'py>, row: &Index) -> PyResult<Bound<'py, PyDict>> {
    use pyo3::types::IntoPyDict;
    INDEX_FIELDS.into_iter().zip(row.into_pyobject(py)?.iter()).into_py_dict(py)
}

#[pyfunction]
pub(crate) fn conversion(value: Option<&Bound<'_, PyAny>>) -> PyResult<Option<Conversion>> {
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
pub(super) fn decode_conversion(py: Python<'_>, value: Option<Conversion>) -> PyResult<Option<Py<PriceValueConversion>>> {
    evidence(py, &value)
}

pub(crate) fn evidence(py: Python<'_>, value: &Option<Conversion>) -> PyResult<Option<Py<PriceValueConversion>>> {
    let Some(fields) = conversion_dict(py, value)? else { return Ok(None) };
    let model = Bound::new(py, PriceValueConversion)?;
    model.getattr("__dict__")?.cast::<PyDict>()?.update(fields.as_mapping())?;
    Ok(Some(model.unbind()))
}

pub(crate) fn conversion_dict<'py>(py: Python<'py>, value: &Option<Conversion>) -> PyResult<Option<Bound<'py, PyDict>>> {
    let Some(value) = value else { return Ok(None) };
    let reference = PyDict::new(py);
    if let Some((quote, base, generation)) = &value.3 {
        reference.set_item("quote_index", index_dict(py, quote)?)?;
        reference.set_item("base_index", index_dict(py, base)?)?;
        reference.set_item("generation", generation)?;
    }
    let out = PyDict::new(py);
    out.set_item("price_currency", &value.0)?;
    out.set_item("value_currency", &value.1)?;
    out.set_item("rate", value.2)?;
    out.set_item("reference", reference)?;
    Ok(Some(out))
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

use super::{price::PyPrice, ledger::{facts::PyOrder, assets::PyAssets}};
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
    if let Ok(order) = obj.cast::<PyOrder>() {
        return payload(order.get().to_dict(obj.py())?.as_any());
    }
    macro_rules! snapshot {
        ($($kind:ty),*) => {
            $(if let Ok(view) = obj.cast::<$kind>() {
                return payload(view.get()._snapshot(obj.py())?.as_any());
            })*
        };
    }
    snapshot!(
        PyPrice,
        PyAssets,
        super::ledger::assets::PyPosition,
        super::ledger::assets::PyFee,
        super::ledger::facts::PyTrade
    );
    Err(pyo3::exceptions::PyTypeError::new_err(
        "无法转换交易扩展字段",
    ))
}

