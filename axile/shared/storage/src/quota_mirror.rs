//! 每个快照包含当前账户全部未提交的额度会话，按累计值覆盖，落库后移除。
use crate::quota::{Delta, Deposit, Record, Session, State};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

pub enum QuotaMessage {
    Open(Session),
    Update {
        session: String,
        deltas: Vec<Delta>,
        warning: Option<Box<Record>>,
    },
    Commit(String),
}

impl State {
    pub fn apply(&mut self, message: QuotaMessage) {
        match message {
            QuotaMessage::Open(metadata) => {
                self.sessions.insert(
                    metadata.instance_id.clone(),
                    Deposit {
                        metadata: Some(metadata),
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
                    if deposit
                        .deltas
                        .get(&row.delta_uid)
                        .is_none_or(|old| old.delta_count < row.delta_count)
                    {
                        deposit.deltas.insert(row.delta_uid.clone(), row);
                    }
                }
                if let Some(event) = warning {
                    deposit.warnings.insert(event.event_uid.clone(), *event);
                }
            }
        }
    }
}

#[derive(Clone)]
pub struct QuotaMirror {
    account: i64,
    state: Arc<Mutex<State>>,
}

impl QuotaMirror {
    pub fn new(account: i64) -> Self {
        Self {
            account,
            state: Default::default(),
        }
    }

    pub fn accept(&self, snapshot: State) -> Result<(), &'static str> {
        for (id, deposit) in &snapshot.sessions {
            let metadata = deposit.metadata.as_ref().ok_or("缺少额度会话")?;
            let execution = &metadata.execution_id;
            if id.is_empty()
                || execution.is_empty()
                || metadata.context_kind.is_empty()
                || metadata.source.is_empty()
                || metadata.timezone.is_empty()
                || &metadata.instance_id != id
                || metadata.account_id != self.account
                || metadata.started_at_ms.is_none()
                || metadata.status != "active"
            {
                return Err("额度会话身份无效");
            }
            let prefix = format!("{execution}:{id}:");
            for (uid, row) in &deposit.deltas {
                if row.delta_count <= 0 {
                    return Err("额度计数无效");
                }
                if row.account_id != self.account
                    || &row.execution_id != execution
                    || &row.delta_uid != uid
                    || !uid.starts_with(&prefix)
                {
                    return Err("额度增量不属于当前会话");
                }
            }
            for (uid, event) in &deposit.warnings {
                let warning = event
                    .metadata
                    .as_ref()
                    .and_then(|m| m.quota_warning.as_ref());
                if event.account_id != self.account
                    || &event.execution_id != execution
                    || &event.event_uid != uid
                    || !uid.starts_with(&prefix)
                    || warning.is_none_or(|w| {
                        w.account_id != self.account || &w.execution_id != execution
                    })
                {
                    return Err("额度预警不属于当前会话");
                }
            }
        }
        *self.state.lock().unwrap() = snapshot;
        Ok(())
    }

    pub(crate) fn active_sessions(&self) -> Value {
        let state = self.state.lock().unwrap();
        json!(state
            .sessions
            .values()
            .map(|s| &s.metadata)
            .collect::<Vec<_>>())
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

impl State {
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
            let mut session = deposit.metadata.as_ref().unwrap().clone();
            session.finished_at_ms = Some(now);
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
