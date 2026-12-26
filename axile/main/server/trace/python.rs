//! Python callers bind a source site once. Never stringify arbitrary objects.
use axile_trace::{Value, MAX_FIELDS};
use pyo3::{
    prelude::*,
    types::{PyBool, PyBytes, PyFloat, PyInt, PyString, PyTuple},
};

use crate::runtime::trace::Operation;

/// Captured by async adapters before yielding. No writer or pending row
/// crosses threads. A child process always allocates a fresh Context.
#[pyclass(frozen)]
pub(crate) struct TraceOperation(pub(crate) Operation, u64);

#[pymethods]
impl TraceOperation {
    #[new]
    fn new(account: i64, run: String) -> PyResult<Self> {
        if uuid::Uuid::parse_str(&run).is_err() {
            return Err(pyo3::exceptions::PyValueError::new_err(
                "invalid operation id",
            ));
        }
        Ok(Self(Operation::new(account, run, "script"), 0))
    }
    #[staticmethod]
    pub(crate) fn capture() -> Option<Self> {
        Operation::current().map(|op| Self(op, axile_accounting::decision::current()))
    }
    #[staticmethod]
    #[pyo3(signature=(function,*args,**kwargs))]
    fn report<'py>(
        function: &Bound<'py, PyAny>,
        args: &Bound<'py, PyTuple>,
        kwargs: Option<&Bound<'py, pyo3::types::PyDict>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        crate::runtime::trace::record(|| function.call(args, kwargs))
    }

    #[getter]
    fn incomplete(&self) -> bool {
        self.0.incomplete()
    }

    fn mark_incomplete(&self) {
        self.0.mark_incomplete()
    }

    fn identity(&self) -> (i64, String) {
        (self.0.account(), self.0.id().to_owned())
    }
    #[pyo3(signature=(function,*args,**kwargs))]
    fn call<'py>(
        &self,
        function: &Bound<'py, PyAny>,
        args: &Bound<'py, PyTuple>,
        kwargs: Option<&Bound<'py, pyo3::types::PyDict>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let _leg = (self.1 != 0).then(|| crate::runtime::trace::observe(self.1));
        self.0.run(|| function.call(args, kwargs))
    }
}

#[pyclass(frozen)]
pub(crate) struct TraceSite {
    build: u128,
    site: u32,
    leg: Option<Py<PyAny>>,
    owner: Option<Py<PyAny>>,
}

#[pymethods]
impl TraceSite {
    #[new]
    #[pyo3(signature=(build, site, leg=None,owner=None))]
    fn new(
        build: u128,
        site: u32,
        leg: Option<Py<PyAny>>,
        owner: Option<Py<PyAny>>,
    ) -> PyResult<Self> {
        if build == 0 || site == 0 {
            return Err(pyo3::exceptions::PyValueError::new_err(
                "invalid trace site",
            ));
        }
        Ok(Self {
            build,
            site,
            leg,
            owner,
        })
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
            let emit =
                || crate::runtime::trace::dynamic(self.build, self.site, &values[..args.len()]);
            if Operation::current().is_some() {
                emit();
                return;
            }
            let owner = self
                .owner
                .as_ref()
                .and_then(|f| f.bind(args.py()).call0().ok());
            if let Some(op) = owner.as_ref().and_then(|v| v.cast::<TraceOperation>().ok()) {
                op.get().0.run(emit);
            } else {
                emit();
            }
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
    } else if v.is_instance_of::<PyInt>() {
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
