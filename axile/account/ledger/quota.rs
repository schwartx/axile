//! 额度桶、审计记录与等待者在账户内共享。持锁期间只读写内存。
use crate::runtime::{Error,Result};
use std::{collections::HashMap,sync::{Arc,Mutex}};
use tokio::sync::Notify;
use axile_accounting::control::{AuditRow,ControlSession,Hit,Policy};
#[path="control_records.rs"]
mod control_records;
#[path="projection.rs"]
mod projection;
use axile_storage::QuotaMessage;
use projection::*;
use serde_json::{json, Value};

#[derive(Default)]
struct RequestFields {
    seq: u64,
    incomplete: bool,
    fields: HashMap<usize, Value>,
}


#[derive(Clone,serde::Serialize)]
pub(crate) struct Identity {
    pub account_id:Option<u128>,
    pub broker_type:String,
    pub execution_id:Option<String>,
    pub instance_id:String,
    pub context_kind:String,
    pub source:String,
    pub started_at_ms:i64,
}
#[derive(Default)]
pub(crate) struct Counters(pub axile_accounting::control::Risk, HashMap<String,RequestFields>,pub HashMap<u64,Arc<Notify>>,pub Option<Arc<Notify>>);
pub(crate) type Shared=Arc<Mutex<Counters>>;
impl Counters {
    pub fn wake(&self){
        for event in self.2.values(){event.notify_one();}
    }
    pub fn signal(&self,ticket:Option<u64>){
        if let Some(id)=ticket {
            if let Some(event)=self.2.get(&id).or(self.3.as_ref()){event.notify_one();}
        }
    }
    pub(crate) fn open_control(
        shared:&Shared,
        id: String,
        identity: (Option<u128>, String),
        source: String,
        policy: Policy,
        ms: i64,
        path: Option<String>,
        active: Option<String>,
    ) -> Result<()> {
        let session = ControlSession::from_policy(policy, source)?;
        let w = session.window(ms)?;
        let zone = session.timezone.name();
        let cached = shared.lock().unwrap()
            .0
            .quota
            .baseline
            .as_ref()
            .filter(|(date, tz, _)| *date == w.0 && tz == zone)
            .map(|(_, _, incomplete)| *incomplete);
        let baseline = if let (Some(path), None) = (path, cached) {
            let (day, start, end) =
                axile_storage::effective_window(ms, zone).map_err(Error::invalid)?;
            let request = json!({"account_id":identity.0,"control_date":day,"start_ms":start,"end_ms":end,"active_instance_id":active});
            Some(
                axile_storage::load_baseline(&path,&request)
                    .map_err(|e| Error::internal(e.to_string()))?,
            )
        } else {
            None
        };
        let mut risk = shared.lock().unwrap();
        if let (Some(account), broker_type) = identity {
            risk.0
                .quota
                .bind((account.to_string(), broker_type))
                ?;
        }
        risk.0.quota.prune(&w);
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
            risk.0.quota.baseline = Some((w.0.clone(), zone.into(), incomplete));
            baseline.restore(&mut risk.0.quota, &w);
        }
        risk.1.insert(
            id.clone(),
            RequestFields {
                incomplete,
                ..Default::default()
            },
        );
        risk.0.controls.insert(id, session);
        Ok(())
    }
    pub(crate) fn open_message(&self, io: &Identity) -> Result<Vec<u8>> {
        let id = io.instance_id.clone();
        let session = self.0.control(&id)?;
        let mut metadata = session_metadata(io, session)?;
        metadata["status"] = json!("active");
        metadata["finished_at_ms"] = Value::Null;
        encode_message(QuotaMessage::Open(metadata))
    }
    pub(crate) fn close_control(&mut self, id: &str) {
        self.1.remove(id);
        self.0.controls.remove(id);
    }
    pub(crate) fn control_snapshot(
        &mut self,policy:&axile_storage::account::EffectiveAccountControlPolicy,
        io: &Identity,
        ms: i64,
        display: bool,
        committed: Option<bool>,
    ) -> Result<Vec<u8>> {
        let mut frame = self.snapshot_for(io, ms, display)?;
        if display {
            frame["actual_policy"] = json!(policy);
        }
        if let Some(done) = committed {
            frame["status"] = json!(if done { "idle" } else { "incomplete" });
            frame["committed"] = json!(done);
        }
        let bytes =
            serde_json::to_vec(&frame).map_err(|e| Error::internal(e.to_string()))?;
        Ok(bytes)
    }
    pub(crate) fn flush_control(
        shared:&Shared,path:&str,
        io: &Identity,
        now: i64,
        created: &str,
        close: bool,
    ) -> Result<(Option<Vec<u8>>, Option<String>)> {
        let id = io.instance_id.clone();
        let slf=shared.lock().unwrap();
        let session = slf.0.control(&id)?;
        let mut events = Vec::new();
        for (&i, row) in &session.events {
            if ControlSession::diagnostic(row) {
                events.push(slf.event(io, &id, session, i, row)?);
            }
        }
        if !close && events.is_empty() {
            return Ok((None, None));
        }
        let mut request = json!({"events":events,"warning_created_at":created,"counter_deltas":[]});
        let mut receipt = None;
        if close {
            let deltas = Self::deltas_for(session, io, &id, None)?;
            let counts = deltas
                .iter()
                .map(|row| {
                    (
                        row["delta_uid"].as_str().unwrap().to_owned(),
                        row["delta_count"].as_i64().unwrap(),
                    )
                })
                .collect();
            request["counter_deltas"] = Value::Array(deltas);
            let mut metadata = session_metadata(io, session)?;
            metadata["finished_at_ms"] = json!(now);
            request["close_session"] = metadata;
            receipt = Some(QuotaMessage::Commit {
                session: id,
                counts,
            });
        }
        drop(slf);
        let result = axile_storage::flush_records(path,&request)
            .map_err(|e| Error::internal(e.to_string()))?;
        if let Some(error) = result["warning_error"].as_str() {
            return Ok((None, Some(error.to_owned())));
        }
        Ok((receipt.map(encode_message).transpose()?, None))
    }
    pub(crate) fn control_fields(
        &mut self,
        io: &Identity,
        index: usize,
        fields: &serde_json::Map<String,Value>,
    ) -> Result<Option<String>> {
        let id = io.instance_id.clone();
        self.remember_fields(&id, index, fields)?;
        let session = self.0.control(&id)?;
        let (request, ms, _, blocked, _) = &session.events[&index].0;
        blocked
            .as_ref()
            .map(|hit| {
                detail(io, session, &request.2, request.3.as_deref(), *ms, hit)
                    .map(|v| v["message"].as_str().unwrap().to_owned())
            })
            .transpose()
    }
    pub(crate) fn control_mirror(&self, io: &Identity, index: usize) -> Result<Vec<u8>> {
        let id = io.instance_id.clone();
        let session = self.0.control(&id)?;
        let row = &session.events[&index];
        let warning = if row.0 .4.is_some() {
            Some(self.event(io, &id, session, index, row)?)
        } else {
            None
        };
        let deltas = Self::deltas_for(session, io, &id, Some(index))?;
        encode_message(QuotaMessage::Update {
            session: id,
            deltas,
            warning,
        })
    }
    pub(crate) fn confirm(&mut self, id: &str, index: usize, ms: i64, now: f64) -> Result<()> {
        let b = &mut self.0;
        let session = b
            .controls
            .get_mut(id)
            .ok_or_else(|| Error::internal("流控会话已结束"))?;
        b.quota.confirm(session, index, ms, now).map_err(Into::into)
    }
    pub(crate) fn finish(
        &mut self,
        id: &str,
        index: usize,
        outcome: String,
        order: Option<String>,
        limit: Option<(&str, i64)>,
    ) -> Result<()> {
        if let Some((scope, until)) = limit {
            self.0.quota.feedback(scope, until);
        }
        let session = self
            .0
            .controls
            .get_mut(id)
            .ok_or_else(|| Error::internal("流控会话已结束"))?;
        session.outcome(index, outcome, order).map_err(Into::into)
    }
}

fn session_metadata(io:&Identity,session:&ControlSession)->Result<Value>{
    let mut metadata=json!(io);
    metadata.as_object_mut().unwrap().remove("broker_type");
    metadata["timezone"]=json!(session.timezone.name());
    Ok(metadata)
}
fn encode_message(message: QuotaMessage) -> Result<Vec<u8>> {
    serde_json::to_vec(&message).map_err(|e| Error::internal(e.to_string()))
}

use axile_accounting::control::{Ticket,Progress};
use crate::runtime::clock::Clock;
pub(crate) type Permit=(Option<f64>,bool,Option<Ticket>);

impl Counters {
    pub fn acquire<E:From<Error>>(
        shared:&Shared, id:&str, source:&str, operation:&str, symbol:Option<&str>,order:Option<&str>,
        (deadline,cleanup,reserved):Permit, mut check:impl FnMut(bool,bool)->std::result::Result<(),E>,
        time:impl Fn()->std::result::Result<(i64,f64),E>,
        mut wait:impl FnMut(&Notify,Option<f64>,i64,f64)->std::result::Result<(),E>
    )->std::result::Result<usize,E>{
        if !axile_accounting::control::operations().any(|op|op==operation){
            return Err(Error::invalid(format!("未知账户指令: {operation}")).into());
        }
        let (mut ms,_)=time()?;
        let key=shared.lock().unwrap().0.enqueue_operation(id,reserved,operation,symbol,ms,deadline).map_err(Error::from)?;
        let mut waiter=None;
        let result=(||loop{
            check(!cleanup,reserved.is_some())?;
            let now;
            (ms,now)=time()?;
            let mut state=shared.lock().unwrap();
            match state.0.progress_operation(id,key,source,order,ms,now).map_err(Error::from)? {
                Progress::Timeout=>return Err(Error::new(tonic::Code::DeadlineExceeded,"等待账户流控额度超时").into()),
                Progress::Complete(index)=>return Ok(index),
                Progress::Wait(delay)=>{
                    let event=waiter.get_or_insert_with(||{
                        let event=Arc::new(Notify::new());
                        state.2.insert(key.1,event.clone());
                        event
                    });
                    state.signal(state.0.quota.next(ms));
                    drop(state);
                    wait(event,delay,ms,now)?;
                }
            }
        })();
        let mut state=shared.lock().unwrap();
        let next=state.0.quota.release(key,ms);
        state.2.remove(&key.1);
        state.signal(next);
        result
    }
    pub async fn wait(event:&Notify,clock:&Clock,until:Option<f64>){
        if let Some(at)=until {
            tokio::select!{_=event.notified()=>(),_=clock.wait_deadline(at)=>()}
        }else{event.notified().await;}
    }
}
