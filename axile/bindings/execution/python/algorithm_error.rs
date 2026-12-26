//! Python 策略异常转换。
use axile_accounting::engine::Failure;
use pyo3::prelude::*;

pub(super) fn truth(exc: &Bound<'_, PyAny>, name: &str) -> bool {
    exc.getattr(name)
        .is_ok_and(|v| v.is_truthy().unwrap_or(false))
}
fn rejected(exc: &Bound<'_, PyAny>) -> bool {
    exc.getattr("return_code").is_ok_and(|v| !v.is_none()) || truth(exc, "order_rejected")
}
pub(super) fn failure(py: Python<'_>, err: &PyErr) -> PyResult<Failure> {
    let exc = err.value(py);
    // Only known control-flow errors supply the external execution message.
    // Never call an arbitrary algorithm exception's __str__ on the fallback.
    let message = || -> PyResult<String> { Ok(exc.str()?.to_str()?.to_owned()) };
    if err.matches(
        py,
        py.import("axile.algorithms.core.context")?
            .getattr("ExecutionError")?,
    )? {
        return Ok(Failure {
            code: exc.getattr("code")?.extract()?,
            message: message()?,
            blocked: truth(exc, "blocked"),
            retry_after: exc.getattr("retry_after")?.extract()?,
        });
    }
    if err.is_instance_of::<crate::bindings::quota::risk::AccountControlBlockedError>(py) {
        return Ok(Failure::blocked(
            "COMMON.ACCOUNT_CONTROL.BLOCKED",
            message()?,
        ));
    }
    if err.matches(
        py,
        py.import("axile.shared.market_data")?
            .getattr("MarketDataUnavailableError")?,
    )? {
        return Ok(Failure::blocked(
            exc.getattr("reason_code")?.extract::<&str>()?,
            message()?,
        ));
    }
    let (code, message): (&str, String) =
        if err.matches(py, py.import("asyncio")?.getattr("CancelledError")?)? {
            ("COMMON.EXECUTION.CANCELLED", "策略协程已取消".into())
        } else {
            let format = py
                .import("axile.algorithms.exceptions")?
                .getattr("execution_error_message")?;
            if rejected(exc) {
                (
                    "COMMON.ORDER.REJECTED",
                    format.call1((exc, "报单"))?.extract()?,
                )
            } else {
                ("COMMON.EXECUTION.ERROR", format.call1((exc,))?.extract()?)
            }
        };
    Ok(Failure {
        code: code.into(),
        message,
        blocked: false,
        retry_after: None,
    })
}
