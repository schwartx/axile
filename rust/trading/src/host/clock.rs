//! Python 插件只借用账户的 Rust 时钟。虚拟时间由外部事件显式推进。
use crate::runtime::clock::Clock;
use pyo3::{exceptions::PyValueError, prelude::*};
use std::{sync::Arc, time::Duration};

#[pyclass(frozen, module = "axile.server._native._core")]
pub(super) struct AccountClock(pub Arc<Clock>);

#[pymethods]
impl AccountClock {
    #[new]
    #[pyo3(signature=(start_us=None))]
    fn new(start_us: Option<i64>) -> PyResult<Self> {
        if start_us.is_some_and(|us| chrono::DateTime::from_timestamp_micros(us).is_none()) {
            return Err(PyValueError::new_err("时间戳超出范围"));
        }
        Ok(Self(Clock::new(start_us)))
    }

    fn time_us(&self) -> i64 {
        self.0.time_us()
    }
    fn time(&self) -> f64 {
        self.0.time_us() as f64 / 1e6
    }
    fn monotonic(&self) -> f64 {
        self.0.monotonic()
    }
    fn advance_to(&self, us: i64) -> PyResult<()> {
        self.0.advance_to(us).map_err(PyValueError::new_err)
    }
    fn sleep(&self, py: Python<'_>, seconds: f64) -> PyResult<()> {
        let duration = Duration::try_from_secs_f64(seconds)
            .map_err(|_| PyValueError::new_err("无效等待时长"))?;
        py.detach(|| self.0.sleep(duration));
        Ok(())
    }
    fn event_wait(&self, event: &Bound<'_, PyAny>, timeout: f64) -> PyResult<bool> {
        if !self.0.virtual_time() {
            return event.call_method1("wait", (timeout,))?.extract();
        }
        let until = self.monotonic() + timeout;
        // threading.Event 没有可注册的唤醒回调。短等待只让出线程，超时按虚拟时间判定。
        while self.monotonic() < until {
            if event.call_method1("wait", (0.01,))?.is_truthy()? {
                return Ok(true);
            }
        }
        event.call_method0("is_set")?.extract()
    }
    fn until<'py>(&self, py: Python<'py>, deadline: f64) -> PyResult<Bound<'py, PyAny>> {
        let clock = self.0.clone();
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            clock.wait_deadline(deadline).await;
            Ok(())
        })
    }
    #[pyo3(signature=(seconds,*,background=false))]
    fn async_sleep<'py>(
        &self,
        py: Python<'py>,
        seconds: f64,
        background: bool,
    ) -> PyResult<Bound<'py, PyAny>> {
        let _ = background;
        self.until(py, self.monotonic() + seconds.max(0.))
    }
}
