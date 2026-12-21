//! 账户实例的未提交额度。重复传输只取累计计数的最大值。
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

#[derive(Serialize, Deserialize)]
struct Identity {
    account: i64,
    instance: String,
    epoch: String,
    sequence: u64,
    digest: [u8; 32],
}

#[pyo3::pyclass]
pub(crate) struct QuotaChannel(Identity);

#[pyo3::pymethods]
impl QuotaChannel {
    #[new]
    fn new(account: i64, instance: String) -> Self {
        Self(Identity {
            account,
            instance,
            epoch: uuid::Uuid::new_v4().to_string(),
            sequence: 0,
            digest: [0; 32],
        })
    }
    fn identity(&mut self, payload: &[u8]) -> Vec<u8> {
        self.0.sequence += 1;
        self.0.digest = Sha256::digest(payload).into();
        serde_json::to_vec(&self.0).expect("quota identity serializes")
    }
}

#[derive(Clone)]
#[pyo3::pyclass(frozen, skip_from_py_object)]
pub struct QuotaMirror(Arc<Mutex<Book>>);

struct Book {
    account: i64,
    instance: String,
    sessions: BTreeMap<String, Deposit>,
}

impl QuotaMirror {
    pub fn new(account: i64, instance: String) -> Self {
        Self(Arc::new(Mutex::new(Book {
            account,
            instance,
            sessions: BTreeMap::new(),
        })))
    }

    pub fn accept(&self, identity: &[u8], payload: &[u8]) -> Result<(), &'static str> {
        let id: Identity = serde_json::from_slice(identity).map_err(|_| "额度确认身份无效")?;
        let mut book = self.0.lock().unwrap();
        if id.account != book.account
            || id.instance != book.instance
            || id.epoch.is_empty()
            || id.sequence == 0
            || id.digest != <[u8; 32]>::from(Sha256::digest(payload))
        {
            return Err("额度账户、实例或消息身份不匹配");
        }
        let message = serde_json::from_slice(payload).map_err(|_| "无效额度消息")?;
        book.apply(message)
    }

    pub(crate) fn active_sessions(&self) -> Value {
        Value::Array(
            self.0
                .lock()
                .unwrap()
                .sessions
                .values()
                .map(|s| s.metadata.clone())
                .collect(),
        )
    }
}

#[derive(Serialize, Deserialize)]
pub enum QuotaMessage {
    Open(Value),
    Update {
        session: String,
        deltas: Vec<Value>,
        warning: Option<Value>,
    },
    Commit {
        session: String,
        counts: BTreeMap<String, i64>,
    },
}

#[pyo3::pymethods]
impl QuotaMirror {
    fn recover(
        &self,
        py: pyo3::Python<'_>,
        path: &str,
        now: i64,
        created: &str,
    ) -> pyo3::PyResult<()> {
        py.detach(|| self.0.lock().unwrap().recover(path, now, created))
            .map_err(crate::python::raise)
    }
}

impl Book {
    fn recover(
        &mut self,
        path: &str,
        now: i64,
        created: &str,
    ) -> Result<(), crate::error::AnalysisError> {
        if self.sessions.is_empty() {
            return Ok(());
        }
        let mut sessions = Vec::new();
        let mut deltas = Vec::new();
        let mut events = Vec::new();
        for deposit in self.sessions.values() {
            let mut session = deposit.metadata.clone();
            session["finished_at_ms"] = json!(now);
            sessions.push(session);
            deltas.extend(deposit.deltas.values());
            events.extend(deposit.warnings.values());
        }
        let request = json!({"recover_sessions":sessions,"counter_deltas":deltas,"events":events,"warning_created_at":created});
        let receipt = crate::control_store::flush_records(path, &request)?;
        if let Some(error) = receipt["warning_error"].as_str() {
            return Err(crate::error::AnalysisError::new("QUOTA_RECOVERY", error));
        }
        self.sessions.clear();
        Ok(())
    }
}

#[derive(Default)]
struct Deposit {
    metadata: Value,
    deltas: BTreeMap<String, Value>,
    warnings: BTreeMap<String, Value>,
}

fn key<'a>(row: &'a Value, field: &str) -> Result<&'a str, &'static str> {
    row[field]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or("额度字段无效")
}

fn count(row: &Value) -> Result<i64, &'static str> {
    row["delta_count"]
        .as_i64()
        .filter(|n| *n > 0)
        .ok_or("额度计数无效")
}

impl Book {
    fn apply(&mut self, message: QuotaMessage) -> Result<(), &'static str> {
        let account = self.account;
        match message {
            QuotaMessage::Open(metadata) => {
                let session = key(&metadata, "instance_id")?.to_owned();
                for field in ["execution_id", "context_kind", "source", "timezone"] {
                    key(&metadata, field)?;
                }
                if metadata["account_id"] != account
                    || !metadata["started_at_ms"].is_i64()
                    || metadata["status"] != "active"
                    || self
                        .sessions
                        .get(&session)
                        .is_some_and(|s| s.metadata != metadata)
                {
                    return Err("额度会话身份无效");
                }
                self.sessions.entry(session).or_default().metadata = metadata;
            }
            QuotaMessage::Commit { session, counts } => {
                if session.is_empty() {
                    return Err("缺少额度会话");
                }
                if let Some(deposit) = self.sessions.get(&session) {
                    for (uid, row) in &deposit.deltas {
                        if count(row)? > counts.get(uid).copied().unwrap_or(0) {
                            return Err("额度会话尚有未提交水位");
                        }
                    }
                }
                self.sessions.remove(&session);
            }
            QuotaMessage::Update {
                session,
                deltas,
                warning,
            } => {
                let deposit = self.sessions.get_mut(&session).ok_or("额度会话尚未登记")?;
                let execution = key(&deposit.metadata, "execution_id")?;
                let prefix = format!("{execution}:{session}:");
                if deltas.is_empty() {
                    return Err("缺少额度增量");
                }
                for row in &deltas {
                    count(row)?;
                    if row["account_id"] != account
                        || row["execution_id"] != execution
                        || !key(row, "delta_uid")?.starts_with(&prefix)
                    {
                        return Err("额度增量不属于当前会话");
                    }
                }
                if let Some(event) = warning {
                    let uid = key(&event, "event_uid")?;
                    if event["account_id"] != account
                        || event["execution_id"] != execution
                        || !uid.starts_with(&prefix)
                        || event["metadata"]["quota_warning"]["account_id"] != account
                    {
                        return Err("额度预警不属于当前会话");
                    }
                    deposit.warnings.insert(uid.to_owned(), event);
                }
                for row in deltas {
                    let uid = key(&row, "delta_uid")?;
                    if deposit.deltas.get(uid).map(count).transpose()?.unwrap_or(0) < count(&row)? {
                        deposit.deltas.insert(uid.to_owned(), row);
                    }
                }
            }
        }
        Ok(())
    }
}
