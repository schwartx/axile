//! 连接内的标准委托明细和执行归属。记账接受回报后才发布给读者。
use super::{
    activity::{Activity, Order, OrderRow, Recent},
    assets::Basis,
    Key, PyLedger,
};
use pyo3::{prelude::*, types::PyDict};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

// 方向、类型、数量、价格、状态、累计成交、均价、创建及更新时间。
pub(super) type Fields = (String, String, f64, f64, String, f64, f64, String, String);

pub(super) type FillKey = (String, String, String, String);
pub(super) type Fill = (String, String, f64, f64, f64);

struct Report {
    order: Arc<Order>,
    terminal: bool,
    missing: bool,
    changed: u64,
}

#[derive(Default)]
pub(super) struct Execution {
    pub id: Option<String>,
    pub interruption: Option<String>,
    pub owned: HashSet<Key>,
    pub sending: HashMap<String, usize>,
    pub unclaimed: HashSet<Key>,
}

impl Execution {
    pub fn external(&mut self, key: Key) -> bool {
        if self.id.is_none() || self.interruption.is_some() || self.owned.contains(&key) {
            return false;
        }
        if self.sending.contains_key(&key.0) {
            self.unclaimed.insert(key);
            return false;
        }
        self.interruption = Some(format!(
            "检测到本轮之外的委托或成交 {} {}，停止调仓",
            key.0, key.1
        ));
        true
    }
}

#[derive(Default)]
pub(super) struct Session {
    pub execution: Execution,
    reports: HashMap<Key, Report>,
    terminal: BTreeMap<u64, Key>,
    pub version: u64,
    pub baseline: u64,
    pub invalidated: u64,
    pub complete: bool,
    pub error: Option<String>,
    pub fresh_at: Option<f64>,
    pub activity: Activity,
    pub metadata: Recent<Key, Py<PyDict>>,
    pub basis: Option<Basis>,
    pub sampled: String,
}

impl Session {
    pub fn new(version: u64, error: Option<String>) -> Self {
        Self {
            version,
            baseline: version,
            invalidated: version,
            error,
            ..Self::default()
        }
    }

    pub fn get(&self, key: &Key) -> Option<&Order> {
        self.reports.get(key).map(|r| r.order.as_ref())
    }

    pub fn missing(&self, key: &Key) -> bool {
        self.reports.get(key).is_some_and(|r| r.missing)
    }

    pub fn is_terminal(&self, key: &Key) -> bool {
        self.reports.get(key).is_some_and(|r| r.terminal)
    }

    pub fn known_symbols(&self) -> PyResult<Vec<String>> {
        let symbols: std::collections::BTreeSet<_> = self
            .reports
            .iter()
            .filter(|(_, r)| !r.terminal)
            .map(|(key, _)| key.0.clone())
            .collect();
        if self.reports.len() > 8192 || symbols.len() > 4096 {
            return Err(pyo3::exceptions::PyValueError::new_err(
                "replay_interest_budget",
            ));
        }
        Ok(symbols.into_iter().collect())
    }

    pub fn idle(&self) -> bool {
        self.complete && self.reports.len() == self.terminal.len()
    }

    pub fn active(
        &self,
        py: Python<'_>,
        symbol: Option<&str>,
        include_missing: bool,
    ) -> Vec<OrderRow> {
        let mut rows: Vec<_> = self
            .reports
            .iter()
            .filter(|(k, r)| {
                !r.terminal && (include_missing || !r.missing) && symbol.is_none_or(|s| k.0 == s)
            })
            .collect();
        rows.sort_unstable_by_key(|(_, r)| r.changed);
        rows.into_iter()
            .map(|(k, r)| {
                let mut row = r.order.row(py, k);
                if r.missing {
                    row.1 .4 = "状态未知".into();
                }
                row
            })
            .collect()
    }

    pub fn resolved(&self, py: Python<'_>) -> Vec<OrderRow> {
        self.terminal
            .values()
            .skip(self.terminal.len().saturating_sub(512))
            .map(|k| self.reports[k].order.row(py, k))
            .collect()
    }

    pub fn invalidate(&mut self, message: String) {
        self.version += 1;
        self.invalidated = self.version;
        self.complete = false;
        self.error = Some(message);
        self.fresh_at = None;
    }
}

impl PyLedger {
    pub(super) fn publish(&mut self, key: Key, order: Order, sampled: String) {
        let terminal = order.terminal();
        let order = Arc::new(order);
        let session = &mut self.session;
        session.version += 1;
        session.sampled = sampled;
        session.activity.observe(key.clone(), order.clone());
        let changed = session.version;
        let old = session.reports.insert(
            key.clone(),
            Report {
                order,
                terminal,
                missing: false,
                changed,
            },
        );
        if let Some(old) = old.filter(|r| r.terminal) {
            session.terminal.remove(&old.changed);
        }
        if terminal {
            session.terminal.insert(changed, key);
            if session.terminal.len() > 4096 {
                let (_, removed) = session.terminal.pop_first().unwrap();
                session.reports.remove(&removed);
                self.account.forget_order(&removed);
            }
        }
    }

    pub(super) fn accepts(&self, key: &Key, filled: f64, watermark: Option<u64>) -> bool {
        self.session.reports.get(key).is_none_or(|r| {
            filled >= r.order.fields.5 && watermark.is_none_or(|w| !r.terminal && r.changed <= w)
        })
    }

    pub(super) fn finish_sync(
        &mut self,
        keys: HashSet<Key>,
        watermark: u64,
        drop_missing: bool,
        symbol: Option<&str>,
        started: Option<f64>,
    ) {
        let session = &mut self.session;
        session.version += 1;
        let version = session.version;
        session.reports.retain(|key, r| {
            if r.terminal
                || r.changed > watermark
                || keys.contains(key)
                || symbol.is_some_and(|s| key.0 != s)
            {
                return true;
            }
            if drop_missing {
                self.account.forget_order(key);
                return false;
            }
            r.missing = true;
            r.changed = version;
            true
        });
        if symbol.is_none() {
            session.baseline = session.version;
            if watermark >= session.invalidated {
                session.complete = true;
                session.error = None;
                session.fresh_at = started;
            }
        }
    }
}

impl PyLedger {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn accept_report(
        &mut self,
        py: Python<'_>,
        (key, fields, extra): OrderRow,
        closing: Option<bool>,
        queried: bool,
        submitted: bool,
        watermark: Option<u64>,
        sampled: String,
    ) -> PyResult<(bool, bool)> {
        if submitted {
            self.register_submission(key.clone());
        }
        let reject = Ok((false, false));
        if !self.accepts(&key, fields.5, watermark) {
            return reject;
        }
        let previous = self.session.get(&key);
        let increased = fields.5 > previous.map_or(0., |r| r.fields.5);
        let order = Order::merge(py, previous, fields, extra)?;
        let changed = match previous {
            Some(old) => !order.same(py, old)?,
            None => true,
        };
        let terminal = order.terminal();
        let fields = &order.fields;
        let revision = self.account.revision;
        if submitted && fields.4 == "已报" {
            if previous.is_some() {
                return reject;
            }
        } else if fields.4 == "状态未知" {
            if self.session.is_terminal(&key) {
                return reject;
            }
        } else if !self.order(
            key.clone(),
            fields.2,
            fields.5,
            terminal,
            fields.4 == "已撤销",
            closing,
            queried,
        ) {
            return reject;
        }
        let interrupt = !submitted
            && revision != self.account.revision
            && (!terminal || (increased && !(queried && self.account.order_ready(&key))))
            && self.session.execution.external(key.clone());
        if changed || self.session.missing(&key) {
            self.publish(key, order, sampled);
        }
        Ok((true, interrupt))
    }
}
