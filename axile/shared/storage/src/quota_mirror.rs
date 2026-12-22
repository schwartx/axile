//! 每个快照包含当前账户全部未提交的额度会话，按累计值覆盖，落库后移除。
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct QuotaState {
    sessions: BTreeMap<String, Deposit>,
}

pub enum QuotaMessage {
    Open(Value),
    Update {
        session: String,
        deltas: Vec<Value>,
        warning: Option<Value>,
    },
    Commit(String),
}

impl QuotaState {
    pub fn apply(&mut self, message: QuotaMessage) {
        match message {
            QuotaMessage::Open(metadata) => {
                let id = metadata["instance_id"].as_str().unwrap().to_owned();
                self.sessions.insert(
                    id,
                    Deposit {
                        metadata,
                        ..Default::default()
                    },
                );
            }
            QuotaMessage::Commit(id) => {
                self.sessions.remove(&id);
            }
            QuotaMessage::Update {
                session,
                deltas,
                warning,
            } => {
                let Some(deposit) = self.sessions.get_mut(&session) else {
                    return;
                };
                for row in deltas {
                    let uid = row["delta_uid"].as_str().unwrap();
                    if deposit
                        .deltas
                        .get(uid)
                        .is_none_or(|old| old["delta_count"].as_i64() < row["delta_count"].as_i64())
                    {
                        deposit.deltas.insert(uid.to_owned(), row);
                    }
                }
                if let Some(event) = warning {
                    deposit
                        .warnings
                        .insert(event["event_uid"].as_str().unwrap().to_owned(), event);
                }
            }
        }
    }
}

#[derive(Clone)]
pub struct QuotaMirror {
    account: i64,
    state: Arc<Mutex<QuotaState>>,
}

impl QuotaMirror {
    pub fn new(account: i64) -> Self {
        Self {
            account,
            state: Default::default(),
        }
    }

    pub fn accept(&self, payload: &[u8]) -> Result<(), &'static str> {
        let snapshot: QuotaState = serde_json::from_slice(payload).map_err(|_| "无效额度快照")?;
        for (id, deposit) in &snapshot.sessions {
            let metadata = &deposit.metadata;
            let execution = key(metadata, "execution_id")?;
            for field in ["context_kind", "source", "timezone"] {
                key(metadata, field)?;
            }
            if key(metadata, "instance_id")? != id
                || metadata["account_id"] != self.account
                || !metadata["started_at_ms"].is_i64()
                || metadata["status"] != "active"
            {
                return Err("额度会话身份无效");
            }
            let prefix = format!("{execution}:{id}:");
            for (uid, row) in &deposit.deltas {
                count(row)?;
                if row["account_id"] != self.account
                    || row["execution_id"] != execution
                    || key(row, "delta_uid")? != uid
                    || !uid.starts_with(&prefix)
                {
                    return Err("额度增量不属于当前会话");
                }
            }
            for (uid, event) in &deposit.warnings {
                if event["account_id"] != self.account
                    || event["execution_id"] != execution
                    || key(event, "event_uid")? != uid
                    || !uid.starts_with(&prefix)
                    || event["metadata"]["quota_warning"]["account_id"] != self.account
                {
                    return Err("额度预警不属于当前会话");
                }
            }
        }
        *self.state.lock().unwrap() = snapshot;
        Ok(())
    }

    pub(crate) fn active_sessions(&self) -> Value {
        Value::Array(
            self.state
                .lock()
                .unwrap()
                .sessions
                .values()
                .map(|s| s.metadata.clone())
                .collect(),
        )
    }

    pub fn recover(
        &self,
        path: &str,
        now: i64,
        created: &str,
    ) -> Result<(), crate::error::AnalysisError> {
        self.state.lock().unwrap().recover(path, now, created)
    }
}

impl QuotaState {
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

#[derive(Clone, Default, Serialize, Deserialize)]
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
