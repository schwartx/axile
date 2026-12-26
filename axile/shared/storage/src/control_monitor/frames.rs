//! 同一监控实例持有去重水位和历史缓存，避免 Python 逐条重建业务数据。
use super::*;
use crate::control_policy::{parse_override, resolve, EffectiveAccountControlPolicy};
use crate::quota::{Snapshot, Waiting};
use crate::quota_mirror::QuotaMirror;
use sha2::{Digest, Sha256};

#[derive(Default)]
struct Cache {
    window: Value,
    signature: Value,
    history: Value,
    previous: Value,
    warnings: BTreeSet<(String, String)>,
}

#[derive(Default)]
pub struct QuotaMonitor {
    accounts: BTreeMap<i64, Cache>,
    version: u64,
    stream_id: String,
    published: BTreeSet<i64>,
}

fn fingerprint(value: &Value) -> String {
    let mut sorted = value.clone();
    sorted.sort_all_objects();
    format!("{:x}", Sha256::digest(sorted.to_string().as_bytes()))[..16].to_owned()
}

fn latest(sessions: &Value) -> Option<&Value> {
    sessions
        .as_array()?
        .iter()
        .rev()
        .find(|s| s["effective_context_kind"] != "account_operation")
}

pub struct QuotaSample {
    pub snapshot: Option<Snapshot>,
    pub account_waiting: Vec<Waiting>,
    pub account_waiting_total: u64,
    pub sampled_at_ms: i64,
    pub stale: bool,
}

impl QuotaSample {
    /// 连接准备也会临时占用主会话。只取当前队列，不沿用终态中的等待项。
    pub fn current_waiting(&self) -> (&[Waiting], u64) {
        if self.stale {
            return (&[], 0);
        }
        if let Some(frame) = self.snapshot.as_ref().filter(|s| s.committed.is_none()) {
            return (&frame.waiting, frame.waiting_total);
        }
        (&self.account_waiting, self.account_waiting_total)
    }
}

fn live<'a>(sample: Option<&'a QuotaSample>, session: Option<&Value>) -> Option<&'a Snapshot> {
    sample?
        .snapshot
        .as_ref()
        .filter(|s| session.is_none_or(|row| row["instance_id"] == s.instance_id) || s.incomplete)
}

fn warning_key(source: &Value, row: &Value) -> Result<(String, String), AnalysisError> {
    let warning: QuotaWarning =
        serde_json::from_value(row.clone()).map_err(|e| invalid(e.to_string()))?;
    Ok((text(source, "instance_id")?.to_owned(), warning.event_id()))
}

fn signature(sessions: &Value) -> Value {
    Value::Array(
        sessions
            .as_array()
            .unwrap()
            .iter()
            .map(|s| json!([s["instance_id"], s["status"]]))
            .collect(),
    )
}

impl Cache {
    fn request(
        &self,
        account: &Value,
        sample: Option<&QuotaSample>,
        now: i64,
        policy: &EffectiveAccountControlPolicy,
    ) -> Result<Value, AnalysisError> {
        let id = integer(account, "id")?;
        let (day, start, end) =
            crate::control_monitor::effective_window(now, &policy.timezone).map_err(invalid)?;
        let zone: Tz = policy.timezone.parse().map_err(|_| invalid("无效时区"))?;
        let minute = DateTime::from_timestamp_millis(now)
            .ok_or_else(|| invalid("无效采样时间"))?
            .with_timezone(&zone)
            .format("%Y-%m-%dT%H:%M:00")
            .to_string();
        let session = latest(&account["sessions"]);
        let frame = live(sample, session);
        let failed = sample.is_some_and(|s| s.stale);
        let mark = session
            .filter(|s| {
                s["id"].is_i64()
                    && s["status"] == "active"
                    && (failed || frame.is_some_and(|s| s.status == "incomplete"))
            })
            .map(|s| &s["instance_id"]);
        let mut warnings = Vec::new();
        if let Some(source) = sample.and_then(|s| s.snapshot.as_ref()) {
            let pending: Vec<_> = source
                .quota_warnings
                .iter()
                .filter(|warning| {
                    let id = warning_id(
                        warning.account_id,
                        &warning.timezone,
                        &warning.control_date,
                        &warning.operation,
                    );
                    !self.warnings.contains(&(source.instance_id.clone(), id))
                })
                .collect();
            if !pending.is_empty() {
                warnings.push(json!({"instance_id":source.instance_id,"warnings":pending}));
            }
        }
        let saved = json!(policy);
        let window = json!([fingerprint(&saved), minute]);
        Ok(json!({
            "account_id":id,"broker_type":account["broker_type"],"control_date":day,
            "timezone":policy.timezone,"start_ms":start,"end_ms":end,"now_ms":now,
            "active_instance_id":frame.map(|s| &s.instance_id),"mark_incomplete":mark,
            "live_sessions":account["live_sessions"],
            "warning_sources":warnings,
            "read_history":self.window!=window,"history_sessions":self.signature,
            "window":window,"saved_policy":saved,
        }))
    }
    fn acknowledge(&mut self, request: &Value, receipt: &Value) -> Result<(), AnalysisError> {
        if receipt["warnings_committed"] == true {
            for source in request["warning_sources"].as_array().unwrap() {
                if receipt["accepted_warning_sources"]
                    .as_array()
                    .unwrap()
                    .contains(&json!([request["account_id"], source["instance_id"]]))
                {
                    for warning in source["warnings"].as_array().unwrap() {
                        self.warnings.insert(warning_key(source, warning)?);
                    }
                }
            }
        }
        if self.warnings.len() > 2048 {
            self.warnings.clear();
        }
        Ok(())
    }
}

fn gaps(state: &Value, request: &Value) -> Result<Vec<Value>, AnalysisError> {
    let day = text(request, "control_date")?;
    let mut result = Vec::new();
    for session in state["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|s| s["status"] == "incomplete")
    {
        let tz: Tz = text(session, "timezone")?
            .parse()
            .map_err(|_| invalid("无效会话时区"))?;
        let date = |ms: i64| {
            DateTime::from_timestamp_millis(ms)
                .map(|d| d.with_timezone(&tz).date_naive().to_string())
                .ok_or_else(|| invalid("无效会话时间"))
        };
        let end = session["finished_at_ms"]
            .as_i64()
            .unwrap_or(integer(request, "now_ms")?);
        if date(integer(session, "started_at_ms")?)?.as_str() <= day && day <= date(end)?.as_str() {
            let mut row = session.clone();
            row.as_object_mut().unwrap().retain(|key, _| {
                matches!(
                    key.as_str(),
                    "instance_id"
                        | "status"
                        | "context_kind"
                        | "source"
                        | "started_at_ms"
                        | "finished_at_ms"
                        | "timezone"
                )
            });
            result.push(row);
        }
    }
    result.sort_by_key(|s| std::cmp::Reverse(s["started_at_ms"].as_i64()));
    Ok(result)
}

impl Cache {
    fn render(
        &self,
        request: &Value,
        state: &Value,
        sample: Option<&QuotaSample>,
        rules: Value,
    ) -> Result<Value, AnalysisError> {
        let now = integer(request, "now_ms")?;
        let sessions = &state["sessions"];
        let session = latest(sessions);
        let current = live(sample, session);
        let sampled = sample
            .filter(|_| current.is_some())
            .map(|s| s.sampled_at_ms);
        let mut gaps = gaps(state, request)?;
        let total = gaps.len();
        gaps.truncate(100);
        let incomplete = total > 0
            || sessions
                .as_array()
                .unwrap()
                .iter()
                .filter(|s| {
                    s["effective_context_kind"] != "account_operation" && s["status"] == "active"
                })
                .count()
                > 1;
        let active = session.is_some_and(|s| s["status"] == "active")
            || current.is_some_and(|s| s.status == "running" && s.incomplete);
        let mut frame = json!({
            "account_id":request["account_id"],"execution_id":null,"instance_id":null,"seq":0,
            "sampled_at_ms":now,"timezone":request["timezone"],"control_date":request["control_date"],
            "minute_start":request["window"][1],"status":"idle","rules":rules,"records":self.history["records"],
            "waiting":[],"waiting_total":0,"incomplete":false
        });
        if let Some(snapshot) = current.filter(|s| active || s.committed == Some(false)) {
            frame = json!(snapshot);
            frame["sampled_at_ms"] = json!(sampled);
        } else if active {
            if !self.previous.is_null() {
                frame = self.previous.clone();
            }
            frame["status"] = json!("unknown");
        } else if incomplete {
            let previous = current.map(|s| json!(s));
            let previous = previous.as_ref().unwrap_or(&self.previous);
            if previous["control_date"] == request["control_date"]
                && !previous["instance_id"].is_null()
            {
                frame = previous.clone();
                frame["status"] = json!("incomplete");
                frame["waiting"] = json!([]);
                frame["waiting_total"] = json!(0);
            }
        }
        if !active {
            let (waiting, total) = sample.map(QuotaSample::current_waiting).unwrap_or_default();
            frame["waiting"] = json!(waiting);
            frame["waiting_total"] = json!(total);
        }
        let stale = active && sampled.is_none_or(|ms| now - ms > 5000);
        let unknown = state["incomplete"] == true || current.is_some_and(|s| s.incomplete);
        let actual = if active {
            frame["actual_policy"].clone()
        } else {
            Value::Null
        };
        let actual_id = (!actual.is_null()).then(|| fingerprint(&actual));
        let saved_id = &request["window"][0];
        let pending = active && json!(actual_id) != *saved_id;
        let records: Vec<_> = frame["records"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|row| {
                let mut record = row.clone();
                record.as_object_mut().unwrap().retain(|k, _| {
                    matches!(
                        k.as_str(),
                        "event_uid"
                            | "occurred_at_ms"
                            | "operation"
                            | "symbol"
                            | "decision"
                            | "outcome"
                            | "metadata"
                    )
                });
                record
            })
            .collect();
        frame.as_object_mut().unwrap().retain(|key, _| {
            matches!(
                key.as_str(),
                "account_id"
                    | "execution_id"
                    | "instance_id"
                    | "seq"
                    | "status"
                    | "sampled_at_ms"
                    | "timezone"
                    | "control_date"
                    | "minute_start"
                    | "rules"
                    | "waiting"
                    | "waiting_total"
                    | "incomplete"
            )
        });
        let fields = json!({
            "history_incomplete":incomplete,"snapshot_stale":stale || (active && current.is_some() && sample.is_some_and(|s| s.stale)),
            "counter_integrity":if unknown{"unknown"}else{"known"},"risk_operations_blocked":false,
            "incomplete_instances":gaps,"incomplete_instances_total":total,
            "counter_recovery":unknown.then_some("historical_gap_retained"),
            "saved_policy":request["saved_policy"],"saved_fingerprint":saved_id,
            "incomplete":incomplete || frame["incomplete"]==true || frame["status"]=="incomplete",
            "stale":stale || frame["status"]=="incomplete","pending_policy":pending,
            "actual_policy":actual,"actual_fingerprint":actual_id,"records":records,
            "call_limits":state["call_limits"]
        });
        frame
            .as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        Ok(frame)
    }
}

pub struct QuotaFrames {
    pub warning_error: Option<String>,
    pub pending: Vec<i64>,
    pub version: u64,
    pub snapshot: Option<Vec<u8>>,
    pub update: Option<Vec<u8>>,
    pub account: Option<Vec<u8>>,
}

impl QuotaMonitor {
    pub fn new() -> Self {
        Self {
            stream_id: uuid::Uuid::new_v4().simple().to_string(),
            ..Self::default()
        }
    }

    pub fn refresh(
        &mut self,
        path: &str,
        sources: BTreeMap<i64, QuotaSample>,
        now: i64,
        created_at: String,
        display: bool,
        mirrors: BTreeMap<i64, QuotaMirror>,
        account_id: Option<i64>,
    ) -> Result<QuotaFrames, AnalysisError> {
        let mut sessions = json!({});
        for (id, mirror) in mirrors {
            sessions[id.to_string()] = mirror.active_sessions();
        }
        let inputs = control_monitor_inputs(path, &sessions)?;
        let mut requests = Vec::new();
        let mut policies = BTreeMap::new();
        for account in inputs["accounts"].as_array().unwrap() {
            let id = integer(account, "id")?;
            let key = text(account, "account_control_preset")?;
            let policy = parse_override(account["account_control_override"].clone())
                .and_then(|o| resolve(key.to_owned(), o.as_ref()))
                .map_err(|e| invalid(e.message))?;
            requests.push(self.accounts.entry(id).or_default().request(
                account,
                sources.get(&id),
                now,
                &policy,
            )?);
            policies.insert(id, policy);
        }
        self.accounts.retain(|key, _| policies.contains_key(key));
        let receipt =
            control_monitor_refresh(path, &json!({"accounts":requests,"created_at":created_at}))?;
        let mut frames = Vec::new();
        let mut changed = Vec::new();
        for (request, state) in requests.iter().zip(receipt["data"].as_array().unwrap()) {
            let id = integer(request, "account_id")?;
            let cache = self.accounts.get_mut(&id).unwrap();
            cache.acknowledge(request, &receipt)?;
            if !state["history"].is_null() {
                cache.history = state["history"].clone();
                cache.signature = signature(&state["sessions"]);
                cache.window = request["window"].clone();
            }
            if !display {
                continue;
            }
            let active = latest(&state["sessions"]).is_some_and(|s| s["status"] == "active");
            let rules = if active
                && (!cache.previous.is_null()
                    || live(sources.get(&id), latest(&state["sessions"])).is_some())
            {
                Value::Null
            } else {
                let policy = policies.remove(&id).unwrap().engine_policy();
                let session = ControlSession::from_policy(policy, String::new())
                    .map_err(|_| invalid("无效流控策略"))?;
                let window = session.window(now).map_err(|_| invalid("无效额度窗口"))?;
                let baseline: crate::control_store::Baseline =
                    serde_json::from_value(cache.history.clone())
                        .map_err(|e| invalid(e.to_string()))?;
                let mut quota = Quota::default();
                baseline.restore(&mut quota, &window);
                json!(quota_rules(&quota, &session, &window, &[]))
            };
            let frame = cache.render(request, state, sources.get(&id), rules)?;
            if frame.as_object().unwrap().iter().any(|(key, val)| {
                !matches!(key.as_str(), "seq" | "sampled_at_ms") && &cache.previous[key] != val
            }) {
                changed.push(frame.clone());
            }
            cache.previous = frame.clone();
            frames.push(frame);
        }
        let warning_error = receipt["warning_error"].as_str().map(str::to_owned);
        let pending = serde_json::from_value(receipt["pending_accounts"].clone())
            .map_err(|e| invalid(e.to_string()))?;
        if !display {
            return Ok(QuotaFrames {
                warning_error,
                pending,
                version: self.version,
                snapshot: None,
                update: None,
                account: None,
            });
        }
        let ids = self.accounts.keys().copied().collect::<BTreeSet<_>>();
        let removed = self.published.difference(&ids).copied().collect::<Vec<_>>();
        self.published = ids;
        let update = if changed.is_empty() && removed.is_empty() {
            None
        } else {
            self.version += 1;
            let freshness=frames.iter().map(|f|json!({
                "account_id":f["account_id"],"sampled_at_ms":f["sampled_at_ms"],"stale":f["stale"]
            })).collect::<Vec<_>>();
            Some(
                json!({"stream_id":self.stream_id,"version":self.version,"kind":"update",
                        "data":changed,"removed":removed,"freshness":freshness})
                .to_string()
                .into_bytes(),
            )
        };
        let snapshot = json!({"stream_id":self.stream_id,"version":self.version,"kind":"snapshot","data":frames});
        let account = account_id
            .and_then(|id| self.accounts.get(&id))
            .map(|c| c.previous.to_string().into_bytes());
        Ok(QuotaFrames {
            warning_error,
            pending,
            version: self.version,
            snapshot: Some(snapshot.to_string().into_bytes()),
            update,
            account,
        })
    }
}
