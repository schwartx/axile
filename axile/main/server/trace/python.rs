//! Python callers bind a source site once. Never stringify arbitrary objects.
use axile_trace::{Value, MAX_FIELDS};
use pyo3::{
    prelude::*,
    types::{PyBool, PyBytes, PyFloat, PyInt, PyString, PyTuple},
};

#[pyclass(frozen)]
pub(crate) struct TraceSite {
    build: u128,
    site: u32,
    leg: Option<Py<PyAny>>,
}

#[pymethods]
impl TraceSite {
    #[new]
    #[pyo3(signature=(build, site, leg=None))]
    fn new(build: u128, site: u32, leg: Option<Py<PyAny>>) -> PyResult<Self> {
        if build == 0 || site == 0 {
            return Err(pyo3::exceptions::PyValueError::new_err(
                "invalid trace site",
            ));
        }
        Ok(Self { build, site, leg })
    }
    #[pyo3(signature=(*args))]
    fn __call__(&self, args: &Bound<'_, PyTuple>) {
        let mut values = [Value::Null; MAX_FIELDS];
        if args.len() > MAX_FIELDS {
            return crate::runtime::trace::invalid_values();
        }
        for (i, slot) in values[..args.len()].iter_mut().enumerate() {
            let Ok(value) = args.get_borrowed_item(i) else {
                return;
            };
            let Some(field) = scalar(value) else {
                return crate::runtime::trace::invalid_values();
            };
            *slot = field;
        }
        let id = self
            .leg
            .as_ref()
            .and_then(|get| get.bind(args.py()).call0().ok()?.extract::<u64>().ok())
            .unwrap_or_default();
        if id == 0 {
            crate::runtime::trace::dynamic(self.build, self.site, &values[..args.len()]);
        } else {
            crate::runtime::trace::leg_values(id, self.build, self.site, &values[..args.len()]);
        }
    }
}

fn scalar<'a, 'py>(v: Borrowed<'a, 'py, PyAny>) -> Option<Value<'a>> {
    if v.is_none() {
        Some(Value::Null)
    } else if v.is_exact_instance_of::<PyBool>() {
        Some(Value::Bool(v.extract().ok()?))
    } else if v.is_exact_instance_of::<PyInt>() {
        v.extract::<i64>()
            .map(Value::Sint)
            .or_else(|_| v.extract::<u64>().map(Value::Uint))
            .ok()
    } else if v.is_exact_instance_of::<PyFloat>() {
        Some(Value::F64(v.extract().ok()?))
    } else if v.is_exact_instance_of::<PyString>() {
        Some(Value::Str(v.extract::<&str>().ok()?))
    } else if v.is_exact_instance_of::<PyBytes>() {
        Some(Value::Bytes(v.extract::<&[u8]>().ok()?))
    } else {
        None
    }
}
