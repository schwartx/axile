//! Python 策略异常转换。
use super::planning::ErrorRow;
use pyo3::prelude::*;

pub(super) fn truth(exc: &Bound<'_, PyAny>, name: &str) -> bool {
    exc.getattr(name)
        .is_ok_and(|v| v.is_truthy().unwrap_or(false))
}
pub(super) fn rejected(exc: &Bound<'_, PyAny>) -> bool {
    exc.getattr("return_code").is_ok_and(|v| !v.is_none()) || truth(exc, "order_rejected")
}
pub(super) fn failure(py: Python<'_>, err: &PyErr) -> PyResult<ErrorRow> {
    let exc = err.value(py);
    let message = exc.str()?.to_str()?.to_owned();
    if err.matches(
        py,
        py.import("axile.algorithms.core.context")?
            .getattr("ExecutionError")?,
    )? {
        return Ok((
            exc.getattr("code")?.extract()?,
            message,
            truth(exc, "blocked"),
            exc.getattr("retry_after")?.extract()?,
        ));
    }
    if err.is_instance_of::<super::ledger::CommandError>(py) {
        let args = exc.getattr("args")?;
        return Ok((
            args.get_item(1)?.extract()?,
            args.get_item(0)?.extract()?,
            true,
            args.get_item(2)?.extract()?,
        ));
    }
    if err.is_instance_of::<super::dispatch::AccountControlBlockedError>(py) {
        return Ok(("COMMON.ACCOUNT_CONTROL.BLOCKED".into(), message, true, None));
    }
    if err.matches(py, py.import("asyncio")?.getattr("CancelledError")?)? {
        return Ok((
            "COMMON.EXECUTION.CANCELLED".into(),
            "策略协程已取消".into(),
            false,
            None,
        ));
    }
    if err.matches(
        py,
        py.import("axile.shared.market_data_validation")?
            .getattr("MarketDataUnavailableError")?,
    )? {
        return Ok((exc.getattr("reason_code")?.extract()?, message, true, None));
    }
    let format = py
        .import("axile.algorithms.exceptions")?
        .getattr("execution_error_message")?;
    let (code, detail) = if rejected(exc) {
        ("COMMON.ORDER.REJECTED", format.call1((exc, "报单"))?)
    } else {
        ("COMMON.EXECUTION.ERROR", format.call1((exc,))?)
    };
    Ok((code.into(), detail.extract()?, false, None))
}
