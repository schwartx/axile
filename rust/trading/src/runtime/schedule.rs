//! 只保留最近的主调仓、补发和盘前准备点。业务时钟、Cron 及交易日历由账户提供。
use pyo3::prelude::*;

struct Step {
    id: String,
    point: f64,
    expires: f64,
}

#[derive(Default)]
#[pyclass(subclass)]
pub(super) struct Schedule {
    #[pyo3(get)]
    next_run: Option<f64>,
    prepare: Option<f64>,
    step: Option<Step>,
    #[pyo3(get)]
    refresh: bool,
}

#[pymethods]
impl Schedule {
    #[new]
    fn new() -> Self {
        Self::default()
    }

    fn configure_points(&mut self, master: Option<f64>, prepare: Option<f64>, refresh: bool) {
        self.next_run = master;
        self.prepare = prepare;
        self.step = None;
        self.refresh = refresh;
    }

    fn set_pending(&mut self, step: Option<(String, f64, f64)>) {
        self.step = step.map(|(id, point, expires)| Step { id, point, expires });
        self.refresh = false;
    }

    fn invalidate_pending(&mut self) -> bool {
        self.refresh |= self.step.is_some();
        self.refresh
    }

    #[getter]
    fn deadline(&self) -> Option<f64> {
        let pending = self.step.as_ref().map(|s| s.point.min(s.expires));
        [self.next_run, self.prepare, pending]
            .into_iter()
            .flatten()
            .reduce(f64::min)
    }

    fn idle_window(&self, now: f64) -> bool {
        !self.refresh && self.step.is_none() && self.deadline().is_none_or(|at| at > now + 60.)
    }

    fn due(&mut self, now: f64) -> Option<(&'static str, f64, Option<String>)> {
        if self.step.as_ref().is_some_and(|s| s.expires <= now) {
            self.refresh = true;
            return None;
        }
        if let Some(at) = self.next_run.filter(|at| *at <= now) {
            return Some(("master", at, None));
        }
        if let Some(step) = self.step.as_ref().filter(|s| s.point <= now) {
            self.refresh = true;
            return Some(("supplement", step.point, Some(step.id.clone())));
        }
        self.prepare
            .filter(|at| *at <= now)
            .map(|at| ("prepare", at, None))
    }

    fn advance(&mut self, next: Option<f64>, supplement: bool) {
        self.next_run = next;
        self.refresh |= supplement;
    }

    fn prepared(&mut self, next: f64) {
        self.prepare = Some(next);
    }
}
