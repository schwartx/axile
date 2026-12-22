//! 只读预览与账户共享 Cron、市场判断及补发截止时间，不创建账户或持久化任务。
use super::{effective, market, midnight, plan_steps, time, Cron, Local, Market};
use crate::runtime::{clock::iso, codec::payload, Error};
use axile_storage::python::json_to_py;
use chrono::{Duration, FixedOffset, NaiveDateTime};
use pyo3::{exceptions::PyValueError, prelude::*};
use serde_json::{json, Value};

fn shanghai(value: NaiveDateTime) -> Local {
    value
        .and_local_timezone(FixedOffset::east_opt(8 * 3600).unwrap())
        .unwrap()
}

fn invalid(error: Error) -> PyErr {
    PyValueError::new_err(error.message)
}

#[pyfunction]
fn validate_account_cron(expr: &str) -> PyResult<()> {
    Cron::parse(expr).map_err(invalid)?;
    Ok(())
}

#[pyclass(frozen, module = "axile.shared._native._trading")]
struct SchedulePreview {
    broker: String,
    descriptor: Value,
    windows: Vec<(u16, u16)>,
    cron: Cron,
    supplement: Option<(u8, u8)>,
}

impl SchedulePreview {
    fn market(&self, point: Local) -> Market {
        Market::at(&self.broker, &self.descriptor, &self.windows, point)
    }

    fn points(&self, base: Local, next: Option<Local>, market: &Market) -> Vec<Local> {
        if let Some((count, interval)) = self.supplement.filter(|_| market.allows(base)) {
            return plan_steps(base, next, market.closes, count.into(), interval.into())
                .1
                .collect();
        }
        vec![base]
    }

    fn item(&self, market: &Market, points: &[Local], index: usize, selected: bool) -> Value {
        let point = points[index];
        let allowed = market.allows(point);
        let unavailable = market.status == "unavailable";
        json!({
            "scheduled_at": iso(point),
            "base_scheduled_at": (selected || self.supplement.is_some()).then(|| iso(points[0])),
            "index": index,
            "effective_count": points.len() - 1,
            "is_last": index + 1 == points.len(),
            "calendar_day": market.day.to_string(),
            "calendar_status": market.status,
            "action": if allowed { "execute" } else { "skip" },
            "unavailable_reason": unavailable.then_some("uncovered"),
            "reason_code": (!allowed).then_some(if unavailable { "CALENDAR.UNAVAILABLE" } else { market.reason }),
            "calendar_id": self.descriptor["calendar"],
            "label": self.descriptor["label"],
            "phase": market.phase,
        })
    }
}

#[pymethods]
impl SchedulePreview {
    #[new]
    fn new(
        broker: String,
        descriptor: &Bound<'_, PyAny>,
        config: &Bound<'_, PyAny>,
        supplement: Option<(u8, u8)>,
    ) -> PyResult<Self> {
        let descriptor = payload(descriptor)?;
        let config = payload(config)?;
        let windows = market::windows(&broker, &descriptor, &config["broker_options"], false)
            .map_err(invalid)?;
        let expr =
            effective(&config, &broker, descriptor["session"] == "cn_stock").map_err(invalid)?;
        let cron = Cron::parse(&expr).map_err(invalid)?;
        Ok(Self {
            broker,
            descriptor,
            windows,
            cron,
            supplement,
        })
    }

    #[getter]
    fn scheduled(&self) -> bool {
        self.cron.scheduled()
    }

    fn status(&self, point: NaiveDateTime) -> &'static str {
        self.market(shanghai(point)).status
    }

    fn page(
        &self,
        py: Python<'_>,
        start: NaiveDateTime,
        exclusive: bool,
        limit: usize,
        selected: Option<Vec<NaiveDateTime>>,
    ) -> PyResult<Py<PyAny>> {
        let mut items = Vec::new();
        if !self.scheduled() {
            return json_to_py(py, &json!([]));
        }
        if let Some(bases) = selected {
            for base in bases.into_iter().map(shanghai) {
                let market = self.market(base);
                let points = self.points(base, self.cron.next(base, true), &market);
                items.push(self.item(&market, &points, 0, true));
            }
        } else {
            let start = shanghai(start);
            // 补发不能越过下一基础点，所以最多只需回看上一组。
            let mut current = self
                .supplement
                .and_then(|_| self.cron.latest(start))
                .or_else(|| self.cron.next(start, exclusive));
            while let Some(base) = current {
                current = self.cron.next(base, true);
                let market = self.market(base);
                let points = self.points(base, current, &market);
                for (index, &point) in points.iter().enumerate() {
                    if point > start || (!exclusive && point == start) {
                        items.push(self.item(&market, &points, index, false));
                    }
                }
                if items.len() >= limit {
                    items.truncate(limit);
                    break;
                }
            }
        }
        json_to_py(py, &Value::Array(items))
    }

    fn next_times(&self, start: NaiveDateTime) -> (Vec<Local>, Vec<Local>) {
        let Some(first) = self.cron.next(shanghai(start), false) else {
            return (Vec::new(), Vec::new());
        };
        let runs: Vec<_> = std::iter::successors(Some(first), |&at| self.cron.next(at, true))
            .take(3)
            .collect();
        let mut executions = Vec::new();
        let mut current = Some(first);
        while let Some(base) = current {
            if (base.date_naive() - first.date_naive()).num_days() > 400 {
                break;
            }
            let market = self.market(base);
            if !market.allows(base) {
                // 下一段可能是当天日盘，不能因凌晨无夜盘跳过整天。
                let minute = self
                    .windows
                    .iter()
                    .map(|w| w.0)
                    .filter(|&m| m > time(base))
                    .min()
                    .unwrap_or(1440);
                current = self
                    .cron
                    .next(midnight(base) + Duration::minutes(minute.into()), false);
                continue;
            }
            current = self.cron.next(base, true);
            executions.extend(self.points(base, current, &market));
            if executions.len() >= 3 {
                executions.truncate(3);
                break;
            }
        }
        (runs, executions)
    }
}

pub(in crate::runtime) fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_function(wrap_pyfunction!(validate_account_cron, m)?)?;
    m.add_class::<SchedulePreview>()
}
