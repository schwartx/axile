//! 额度桶、审计记录与等待者在账户内共享。持锁期间只读写内存。
use crate::runtime::{Error, Result};
use axile_accounting::control::{AuditRow, ControlSession, Hit, Policy};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};
use tokio::sync::Notify;
#[path = "control_records.rs"]
mod control_records;
#[path = "projection.rs"]
mod projection;
use axile_storage::{quota as wire, QuotaMessage};
use projection::*;
use serde_json::json;

struct SnapshotState {
    seq: u64,
    incomplete: bool,
}

pub struct Identity {
    pub account_id: Option<u128>,
    pub broker_type: String,
    pub execution_id: Option<String>,
    pub instance_id: String,
    pub context_kind: String,
    pub source: String,
    pub started_at_ms: i64,
}
#[derive(Default)]
pub(crate) struct Counters {
    pub flow: axile_accounting::control::Risk,
    snapshots: HashMap<String, SnapshotState>,
    pub waiters: HashMap<u64, Arc<Notify>>,
    pub executor: Option<Arc<Notify>>,
}
pub(crate) type Shared = Arc<Mutex<Counters>>;
impl Counters {
    pub fn wake(&self) {
        for event in self.waiters.values() {
            event.notify_one();
        }
    }
    pub fn signal_next(&mut self, ms: i64) {
        let next = self.flow.quota.next(ms);
        self.signal(next);
    }
    pub fn signal(&self, ticket: Option<u64>) {
        if let Some(id) = ticket {
            if let Some(event) = self.waiters.get(&id).or(self.executor.as_ref()) {
                event.notify_one();
            }
        }
    }
    pub(crate) fn open_control(
        shared: &Shared,
        identity: &Identity,
        policy: Policy,
        path: Option<String>,
        active: Option<String>,
    ) -> Result<()> {
        let id = identity.instance_id.clone();
        let ms = identity.started_at_ms;
        let session = ControlSession::from_policy(policy, identity.source.clone())?;
        let w = session.window(ms)?;
        let zone = session.timezone.name();
        let cached = shared
            .lock()
            .unwrap()
            .flow
            .quota
            .baseline
            .as_ref()
            .filter(|(date, tz, _)| *date == w.0 && tz == zone)
            .map(|(_, _, incomplete)| *incomplete);
        let baseline = if let (Some(path), None) = (path, cached) {
            let (day, start, end) =
                axile_storage::effective_window(ms, zone).map_err(Error::invalid)?;
            let request = json!({"account_id":identity.account_id,"control_date":day,"start_ms":start,"end_ms":end,"active_instance_id":active});
            Some(
                axile_storage::load_baseline(&path, &request)
                    .map_err(|e| Error::internal(e.to_string()))?,
            )
        } else {
            None
        };
        let mut risk = shared.lock().unwrap();
        if let Some(account) = identity.account_id {
            risk.flow
                .quota
                .bind((account.to_string(), identity.broker_type.clone()))?;
        }
        risk.flow.quota.prune(&w);
        let incomplete = baseline
            .as_ref()
            .map(|b| b.incomplete)
            .or(cached)
            .unwrap_or(false);
        if let Some(baseline) = baseline {
            if !baseline.valid_buckets() {
                return Err(Error::invalid("无效额度时间桶"));
            }
            if baseline.control_date != w.0 {
                return Err(Error::invalid("额度基线已跨日，请重新准备"));
            }
            risk.flow.quota.baseline = Some((w.0.clone(), zone.into(), incomplete));
            baseline.restore(&mut risk.flow.quota, &w);
        }
        risk.snapshots
            .insert(id.clone(), SnapshotState { seq: 0, incomplete });
        risk.flow.controls.insert(id, session);
        Ok(())
    }
    pub(crate) fn open_message(&self, io: &Identity) -> Result<QuotaMessage> {
        let session = self.flow.control(&io.instance_id)?;
        Ok(QuotaMessage::Open(session_metadata(io, session)))
    }
    pub(crate) fn account_waiting(
        &self,
        account: i64,
        ms: i64,
    ) -> Result<(Vec<wire::Waiting>, u64)> {
        let waiting = self.flow.quota.waiting();
        let rows = self.waiting_rows(Some(account as u128), ms, &waiting)?;
        Ok((rows, waiting.len() as u64))
    }
    pub(crate) fn close_control(&mut self, id: &str) {
        self.snapshots.remove(id);
        self.flow.controls.remove(id);
    }
    pub(crate) fn control_snapshot(
        &mut self,
        policy: &axile_storage::account::EffectiveAccountControlPolicy,
        io: &Identity,
        ms: i64,
        display: bool,
        committed: Option<bool>,
    ) -> Result<wire::Snapshot> {
        let mut frame = self.snapshot_for(io, ms, display)?;
        if display {
            frame.actual_policy = Some(policy.into());
        }
        if let Some(done) = committed {
            frame.status = if done { "idle" } else { "incomplete" }.into();
            frame.committed = Some(done);
        }
        Ok(frame)
    }
    pub(crate) fn flush_control(
        shared: &Shared,
        path: &str,
        io: &Identity,
        now: i64,
        created: &str,
        close: bool,
    ) -> Result<Option<String>> {
        let counters = shared.lock().unwrap();
        let session = counters.flow.control(&io.instance_id)?;
        let mut events = Vec::new();
        for (&i, row) in &session.events {
            if ControlSession::diagnostic(row) {
                events.push(Self::event(io, session, i, row)?);
            }
        }
        if !close && events.is_empty() {
            return Ok(None);
        }
        let mut request = json!({"events":events,"warning_created_at":created,"counter_deltas":[]});
        if close {
            let deltas = Self::deltas_for(session, io, None)?;
            request["counter_deltas"] = json!(deltas);
            let mut metadata = session_metadata(io, session);
            metadata.finished_at_ms = Some(now);
            request["close_session"] = json!(metadata);
        }
        drop(counters);
        let result = axile_storage::flush_records(path, &request)
            .map_err(|e| Error::internal(e.to_string()))?;
        Ok(result["warning_error"].as_str().map(str::to_owned))
    }
    pub(crate) fn blocked(&self, io: &Identity, index: usize) -> Result<Option<(String, String)>> {
        let session = self.flow.control(&io.instance_id)?;
        let (request, ms, _, blocked, _) = &session.events[&index].0;
        blocked
            .as_ref()
            .map(|hit| {
                let hit = detail(
                    io.account_id,
                    session,
                    &request.2,
                    request.3.as_deref(),
                    *ms,
                    hit,
                )?;
                Ok((hit.message, session.control_timestamp(*ms)?.1))
            })
            .transpose()
    }
    pub(crate) fn control_mirror(&self, io: &Identity, index: usize) -> Result<QuotaMessage> {
        let session = self.flow.control(&io.instance_id)?;
        let row = &session.events[&index];
        let warning = if row.0 .4.is_some() {
            Some(Box::new(Self::event(io, session, index, row)?))
        } else {
            None
        };
        let deltas = Self::deltas_for(session, io, Some(index))?;
        Ok(QuotaMessage::Update {
            session: io.instance_id.clone(),
            deltas,
            warning,
        })
    }
    pub(crate) fn confirm(&mut self, id: &str, index: usize, ms: i64, now: f64) -> Result<()> {
        let b = &mut self.flow;
        let session = b
            .controls
            .get_mut(id)
            .ok_or_else(|| Error::internal("流控会话已结束"))?;
        let result = b.quota.confirm(session, index, ms, now);
        self.signal_next(ms);
        result.map_err(Into::into)
    }
    pub(crate) fn finish(
        &mut self,
        id: &str,
        index: usize,
        ms: i64,
        failed: bool,
        order: Option<String>,
        limit: Option<(&str, i64)>,
    ) -> Result<()> {
        if let Some((scope, until)) = limit {
            self.flow.quota.feedback(scope, until);
        }
        let session = self
            .flow
            .controls
            .get_mut(id)
            .ok_or_else(|| Error::internal("流控会话已结束"))?;
        self.flow.quota.finish_permit(session, index);
        let result = session.outcome(index, failed, order);
        self.signal_next(ms);
        result.map_err(Into::into)
    }
}

fn session_metadata(io: &Identity, session: &ControlSession) -> wire::Session {
    wire::Session {
        account_id: io.account_id.unwrap() as i64,
        execution_id: io.execution_id.clone().unwrap(),
        instance_id: io.instance_id.clone(),
        context_kind: io.context_kind.clone(),
        source: io.source.clone(),
        started_at_ms: Some(io.started_at_ms),
        timezone: session.timezone.name().into(),
        status: "active".into(),
        finished_at_ms: None,
    }
}
use crate::runtime::clock::Clock;
use axile_accounting::control::Ticket;
pub(crate) type Permit = (Option<f64>, bool, Option<Ticket>);

impl Counters {
    pub async fn wait(event: &Notify, clock: &Clock, until: Option<f64>) {
        if let Some(at) = until {
            tokio::select! {_=event.notified()=>(),_=clock.wait_deadline(at)=>()}
        } else {
            event.notified().await;
        }
    }
}
