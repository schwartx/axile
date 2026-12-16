//! 连接内的标准委托明细和执行归属。记账接受回报后才发布给读者。
use super::{Key, PyLedger};
use std::collections::{BTreeMap, HashMap, HashSet};

// 方向、类型、数量、价格、状态、累计成交、均价、创建及更新时间。
pub(super) type Fields = (String, String, f64, f64, String, f64, f64, String, String);
pub(super) type Row = (Key, Fields);
pub(super) type FillKey = (String, String, String, String);
pub(super) type Fill = (String, String, f64, f64, f64);

struct Report {
    fields: Fields,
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
    pub fills: HashMap<FillKey, Fill>,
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

    pub fn get(&self, key: &Key) -> Option<&Fields> {
        self.reports.get(key).map(|r| &r.fields)
    }

    pub fn missing(&self, key: &Key) -> bool {
        self.reports.get(key).is_some_and(|r| r.missing)
    }

    pub fn is_terminal(&self, key: &Key) -> bool {
        self.reports.get(key).is_some_and(|r| r.terminal)
    }

    pub fn idle(&self) -> bool {
        self.complete && self.reports.len() == self.terminal.len()
    }

    pub fn active(&self, symbol: Option<&str>, include_missing: bool) -> Vec<Row> {
        let mut rows: Vec<_> = self
            .reports
            .iter()
            .filter(|(k, r)| {
                !r.terminal && (include_missing || !r.missing) && symbol.is_none_or(|s| k.0 == s)
            })
            .collect();
        rows.sort_unstable_by_key(|(_, r)| r.changed);
        rows.into_iter()
            .map(|(k, r)| (k.clone(), r.fields.clone()))
            .collect()
    }

    pub fn resolved(&self) -> Vec<Row> {
        self.terminal
            .values()
            .skip(self.terminal.len().saturating_sub(512))
            .map(|k| (k.clone(), self.reports[k].fields.clone()))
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
    pub(super) fn publish(&mut self, row: Row, terminal: bool) -> Option<Key> {
        let (key, fields) = row;
        let session = &mut self.session;
        session.version += 1;
        let changed = session.version;
        let old = session.reports.insert(
            key.clone(),
            Report {
                fields,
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
                return Some(removed);
            }
        }
        None
    }

    pub(super) fn accepts(&self, key: &Key, filled: f64, watermark: Option<u64>) -> bool {
        self.session.reports.get(key).is_none_or(|r| {
            filled >= r.fields.5 && watermark.is_none_or(|w| !r.terminal && r.changed <= w)
        })
    }

    pub(super) fn finish_sync(
        &mut self,
        keys: HashSet<Key>,
        watermark: u64,
        drop_missing: bool,
        symbol: Option<&str>,
        started: Option<f64>,
    ) -> Vec<Key> {
        let session = &mut self.session;
        let mut removed = Vec::new();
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
                removed.push(key.clone());
                self.account.forget_order(key);
                return false;
            }
            r.missing = true;
            r.fields.4 = "状态未知".into();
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
        removed
    }
}
