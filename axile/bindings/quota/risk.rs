//! 独立额度校验和账户共用扣额逻辑，各自持有计数器。
use super::{
    charge::Meter,
    session::{Guard, Session},
};
use crate::bindings::clock::{self, AccountClock, Clock};
use pyo3::{
    exceptions::PyRuntimeError,
    prelude::*,
    types::{PyCFunction, PyDict},
};
use std::sync::Arc;

pyo3::create_exception!(_trading, AccountControlBlockedError, PyRuntimeError);

#[pyclass(frozen, module = "axile.shared._native._trading")]
pub(in crate::bindings) struct Quota(Session);

#[pymethods]
impl Quota {
    #[new]
    #[pyo3(signature=(*,account_id,execution_id,broker_type,policy,wait_clock=None))]
    fn new(
        py: Python<'_>,
        account_id: Option<u128>,
        execution_id: Option<String>,
        broker_type: String,
        policy: &Bound<'_, PyAny>,
        wait_clock: Option<&AccountClock>,
    ) -> PyResult<Self> {
        let rules = axile_storage::flow_input(policy)?;
        let clock = wait_clock
            .map(|c| c.0.clone())
            .or_else(clock::installed)
            .unwrap_or_else(|| Clock::new(None));
        Ok(Self(
            py.detach(|| {
                Guard::standalone(
                    account_id,
                    broker_type,
                    execution_id,
                    rules,
                    clock,
                    pyo3_async_runtimes::tokio::get_runtime().handle().clone(),
                )
            })
            .map_err(crate::bindings::error::to_py)?,
        ))
    }

    #[staticmethod]
    fn standalone(broker_type: String) -> PyResult<Self> {
        let clock = clock::installed().unwrap_or_else(|| Clock::new(None));
        let rules = ("UTC".into(), Default::default(), Default::default());
        Ok(Self(
            Guard::standalone(
                None,
                broker_type,
                None,
                rules,
                clock,
                pyo3_async_runtimes::tokio::get_runtime().handle().clone(),
            )
            .map_err(crate::bindings::error::to_py)?,
        ))
    }

    #[getter]
    fn execution_id(&self) -> Option<&str> {
        self.0.identity.execution_id.as_deref()
    }
    #[getter]
    fn context_kind(&self) -> &str {
        &self.0.identity.context_kind
    }
    #[getter]
    fn operation_source(&self) -> String {
        self.0.operation_source()
    }

    #[pyo3(signature=(operation,call,*,symbol=None,metadata=None))]
    fn dispatch<'py>(
        &self,
        operation: &str,
        call: &Bound<'py, PyAny>,
        symbol: Option<&str>,
        metadata: Option<&Bound<'py, PyDict>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let py = call.py();
        let order: Option<String> = metadata
            .map(|m| m.get_item("order_id"))
            .transpose()?
            .flatten()
            .map(|v| v.extract::<Option<String>>())
            .transpose()?
            .flatten();
        let charge = match py
            .detach(|| Meter::new(&self.0).acquire(operation, symbol, order.as_deref(), None))
        {
            Err(e) if e.reason() == Some("COMMON.ACCOUNT_CONTROL.BLOCKED") => {
                let err = AccountControlBlockedError::new_err(e.message.clone());
                let exc = err.value(py);
                let io = &self.0.identity;
                exc.setattr("account_id", io.account_id)?;
                exc.setattr("execution_id", io.execution_id.as_deref())?;
                exc.setattr("broker_type", &io.broker_type)?;
                exc.setattr("operation", operation)?;
                exc.setattr("symbol", symbol)?;
                exc.setattr("execution_error", e.message)?;
                return Err(err);
            }
            other => Arc::new(other.map_err(crate::bindings::error::to_py)?),
        };
        let result = (|| {
            let value = if matches!(operation, "place_order" | "cancel_order") {
                let permit = charge.clone();
                let confirm =
                    PyCFunction::new_closure(py, None, None, move |args, _| -> PyResult<_> {
                        permit.confirm().map_err(crate::bindings::error::to_py)?;
                        Ok(args.py().None())
                    })?;
                call.call1((confirm,))?
            } else {
                call.call0()?
            };
            let id = if operation == "place_order" && !value.is_none() {
                Some(value.getattr("order_id")?.extract()?)
            } else {
                None
            };
            Ok::<_, PyErr>((value, id))
        })();
        match result {
            Ok((value, order)) => {
                charge
                    .record(false, order, None)
                    .map_err(crate::bindings::error::to_py)?;
                Ok(value)
            }
            Err(err) => {
                let limit = err.value(py).getattr("rate_limit_observation").ok();
                let limit = limit.as_ref().map(|v| v.extract()).transpose()?.flatten();
                charge
                    .record(true, None, limit)
                    .map_err(crate::bindings::error::to_py)?;
                Err(err)
            }
        }
    }
}
