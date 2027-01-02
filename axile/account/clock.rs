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

type AdvanceHook = Arc<dyn Fn(i64) + Send + Sync>;

struct Manual {
    broker: Mutex<Option<AdvanceHook>>,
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
                broker: Mutex::default(),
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
            Some(_) => self.reading().1,
            None => self.start.elapsed().as_secs_f64(),
        }
    }

    // A single read of the replay frame anchors both time domains.
    pub(super) fn reading(&self) -> (i64, f64) {
        let us = self.time_us();
        let mono = self.manual.as_ref().map_or_else(
            || self.start.elapsed().as_secs_f64(),
            |clock| (us - clock.initial) as f64 / 1e6,
        );
        (us, mono)
    }

    pub fn now(&self) -> String {
        DateTime::<Utc>::from_timestamp_micros(self.time_us())
            .unwrap()
            .to_rfc3339_opts(SecondsFormat::Micros, true)
    }

    pub fn shanghai(&self) -> Local {
        local(self.time_us())
    }

    pub(super) fn set_advance_hook(&self, hook: Option<AdvanceHook>) {
        if let Some(manual) = &self.manual {
            *manual.broker.lock().unwrap() = hook;
        }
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
        drop(current);
        // 插件可能正在读取时钟。跨库调用前先释放两把锁。
        let hook = manual.broker.lock().unwrap().clone();
        if let Some(hook) = hook {
            hook(target.div_euclid(1000));
        }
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
