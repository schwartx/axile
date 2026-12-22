//! 一个账户只有一个业务时钟。虚拟钟只由外部事件推进，通信超时始终使用 Tokio 实时钟。
use chrono::{DateTime, FixedOffset, SecondsFormat, Utc};
use std::{
    sync::{Arc, Condvar, Mutex, Weak},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::sync::watch;

pub type Local = DateTime<FixedOffset>;

pub fn local(us: i64) -> Local {
    DateTime::from_timestamp_micros(us)
        .unwrap()
        .with_timezone(&FixedOffset::east_opt(8 * 3600).unwrap())
}

pub fn iso(t: Local) -> String {
    let precision = if t.timestamp_subsec_micros() == 0 {
        SecondsFormat::Secs
    } else {
        SecondsFormat::Micros
    };
    t.to_rfc3339_opts(precision, false)
}

struct Manual {
    initial: i64,
    value: Mutex<i64>,
    changed: Condvar,
    updates: watch::Sender<i64>,
}

pub struct Clock {
    start: Instant,
    manual: Option<Manual>,
}

static ACCOUNT: Mutex<Weak<Clock>> = Mutex::new(Weak::new());

pub fn installed() -> Option<Arc<Clock>> {
    ACCOUNT.lock().unwrap().upgrade()
}

impl Clock {
    pub fn new(start: Option<i64>) -> Arc<Self> {
        Arc::new(Self {
            start: Instant::now(),
            manual: start.map(|initial| Manual {
                initial,
                value: Mutex::new(initial),
                changed: Condvar::new(),
                updates: watch::channel(initial).0,
            }),
        })
    }

    pub fn install(self: &Arc<Self>) {
        *ACCOUNT.lock().unwrap() = Arc::downgrade(self);
    }

    pub fn uninstall(self: &Arc<Self>) {
        let mut installed = ACCOUNT.lock().unwrap();
        if installed.ptr_eq(&Arc::downgrade(self)) {
            *installed = Weak::new();
        }
    }

    pub fn virtual_time(&self) -> bool {
        self.manual.is_some()
    }

    pub fn time_us(&self) -> i64 {
        match &self.manual {
            Some(clock) => *clock.value.lock().unwrap(),
            None => SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_micros() as i64,
        }
    }

    pub fn ms(&self) -> i64 {
        self.time_us().div_euclid(1000)
    }

    pub fn monotonic(&self) -> f64 {
        match &self.manual {
            Some(clock) => (self.time_us() - clock.initial) as f64 / 1e6,
            None => self.start.elapsed().as_secs_f64(),
        }
    }

    pub fn now(&self) -> String {
        DateTime::<Utc>::from_timestamp_micros(self.time_us())
            .unwrap()
            .to_rfc3339_opts(SecondsFormat::Micros, true)
    }

    pub fn shanghai(&self) -> Local {
        local(self.time_us())
    }

    pub fn advance_to(&self, target: i64) -> Result<(), &'static str> {
        let manual = self.manual.as_ref().ok_or("实时时钟不能推进")?;
        if DateTime::<Utc>::from_timestamp_micros(target).is_none() {
            return Err("时间戳超出范围");
        }
        let mut current = manual.value.lock().unwrap();
        if target < *current {
            return Err("虚拟时间不能倒退");
        }
        *current = target;
        manual.updates.send_replace(target);
        manual.changed.notify_all();
        Ok(())
    }

    pub fn sleep(&self, duration: Duration) {
        if let Some(manual) = &self.manual {
            let mut t = manual.value.lock().unwrap();
            let target = *t + duration.as_micros() as i64;
            while *t < target {
                t = manual.changed.wait(t).unwrap();
            }
        } else {
            std::thread::sleep(duration)
        }
    }

    pub async fn wait_until(&self, us: i64) {
        if let Some(manual) = &self.manual {
            let _ = manual.updates.subscribe().wait_for(|t| *t >= us).await;
        } else {
            let remaining = us - self.time_us();
            if remaining > 0 {
                tokio::time::sleep(Duration::from_micros(remaining as u64)).await;
            }
        }
    }

    pub async fn wait_deadline(&self, at: f64) {
        if let Some(manual) = &self.manual {
            self.wait_until(manual.initial + (at * 1e6).ceil() as i64)
                .await;
        } else {
            tokio::time::sleep_until((self.start + Duration::from_secs_f64(at.max(0.))).into())
                .await;
        }
    }
}

#[cfg(feature = "python")]
use pyo3::{exceptions::PyValueError, prelude::*};

#[cfg(feature = "python")]
#[pyclass(frozen, module = "axile.shared._native._core")]
pub(super) struct AccountClock(pub Arc<Clock>);

#[cfg(feature = "python")]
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
