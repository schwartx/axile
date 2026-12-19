//! 同一监控实例持有去重水位和历史缓存，避免 Python 逐条重建业务数据。
use super::*;
use crate::control_policy::{parse_override, resolve, EffectiveAccountControlPolicy};
use crate::python::{json_to_py, raise};
use pyo3::prelude::*;
use sha2::{Digest, Sha256};

#[derive(Default)]
struct Cache {
    window: Value,
    signature: Value,
    history: Value,
    previous: Value,
    warnings: BTreeSet<(String, String)>,
    outcomes: BTreeMap<String, Value>,
}

#[pyclass]
#[derive(Default)]
pub(crate) struct QuotaMonitor {
    accounts: BTreeMap<i64, Cache>,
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

fn live<'a>(sources: &'a [Value], session: Option<&Value>) -> Option<&'a Value> {
    sources.iter().find(|s| {
        !s[0].is_null()
            && (session.is_none_or(|row| s[0]["instance_id"] == row["instance_id"])
                || s[0]["incomplete"] == true)
    })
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
        sources: &[Value],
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
        let source = live(sources, session);
        let frame = source.map(|s| &s[0]).unwrap_or(&Value::Null);
        let failed = source.map_or_else(|| sources.iter().any(|s| s[2] == true), |s| s[2] == true);
        let mark = session
            .filter(|s| {
                s["id"].is_i64()
                    && s["status"] == "active"
                    && (failed || frame["status"] == "incomplete")
            })
            .map(|s| &s["instance_id"]);
        let mut updates = BTreeMap::new();
        let mut warnings = Vec::new();
        for source in sources.iter().rev().map(|s| &s[0]) {
            for event in source["outcome_updates"].as_array().into_iter().flatten() {
                updates.insert(text(event, "event_uid")?, event);
            }
            let mut pending = Vec::new();
            for warning in source["quota_warnings"].as_array().into_iter().flatten() {
                if !self.warnings.contains(&warning_key(source, warning)?) {
                    pending.push(warning);
                }
            }
            if !pending.is_empty() {
                warnings.push(json!({"instance_id":source["instance_id"],"warnings":pending}));
            }
        }
        let outcomes: Vec<_> = updates
            .into_iter()
            .filter(|(uid, e)| self.outcomes.get(*uid) != Some(*e))
            .map(|(_, e)| e)
            .collect();
        let saved = json!(policy);
        let window = json!([fingerprint(&saved), minute]);
        Ok(json!({
            "account_id":id,"trade_channel":account["trade_channel"],"control_date":day,
            "timezone":policy.timezone,"start_ms":start,"end_ms":end,"now_ms":now,
            "active_instance_id":frame["instance_id"],"mark_incomplete":mark,
            "live_sessions":account["live_sessions"],
            "outcomes":outcomes,"warning_sources":warnings,
            "read_history":self.window!=window,"history_sessions":self.signature,
            "window":window,"saved_policy":saved,
        }))
    }
    fn acknowledge(&mut self, request: &Value, receipt: &Value) -> Result<(), AnalysisError> {
        for event in request["outcomes"].as_array().unwrap() {
            let uid = text(event, "event_uid")?;
            if receipt["updated_uids"]
                .as_array()
                .unwrap()
                .contains(&event["event_uid"])
            {
                self.outcomes.insert(uid.to_owned(), event.clone());
            }
        }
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
        if self.outcomes.len() > 1000 {
            self.outcomes.retain(|uid, _| {
                request["outcomes"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|event| event["event_uid"] == uid.as_str())
            });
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
        sources: &[Value],
        rules: Value,
    ) -> Result<Value, AnalysisError> {
        let now = integer(request, "now_ms")?;
        let sessions = &state["sessions"];
        let session = latest(sessions);
        let source = live(sources, session);
        let sampled = source.and_then(|s| s[1].as_i64());
        let current = source.map(|s| &s[0]).unwrap_or(&Value::Null);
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
            || (current["status"] == "running" && current["incomplete"] == true);
        let mut frame = json!({
            "account_id":request["account_id"],"execution_id":null,"instance_id":null,"seq":0,
            "sampled_at_ms":now,"timezone":request["timezone"],"control_date":request["control_date"],
            "minute_start":request["window"][1],"status":"idle","rules":rules,"records":self.history["records"],
            "waiting":[],"waiting_total":0,"incomplete":false
        });
        if source.is_some() && (active || current["committed"] == false) {
            frame = current.clone();
            frame["sampled_at_ms"] = json!(sampled);
        } else if active {
            if !self.previous.is_null() {
                frame = self.previous.clone();
            }
            frame["status"] = json!("unknown");
        } else if incomplete {
            let previous = if source.is_some() {
                current
            } else {
                &self.previous
            };
            if previous["control_date"] == request["control_date"]
                && !previous["instance_id"].is_null()
            {
                frame = previous.clone();
                frame["status"] = json!("incomplete");
                frame["waiting"] = json!([]);
                frame["waiting_total"] = json!(0);
            }
        }
        let stale = active && sampled.is_none_or(|ms| now - ms > 5000);
        let unknown = state["incomplete"] == true || current["incomplete"] == true;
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
        let mut orders = 0;
        let mut cancels = 0;
        if let Some(rows) = frame["rules"].as_array_mut() {
            rows.retain(|row| {
                if row["scope"] != "calls" {
                    return true;
                }
                let n = row["value"].as_i64().unwrap_or_default();
                match row["operation"].as_str() {
                    Some("order_calls") => orders = n,
                    Some("cancel_calls") => cancels = n,
                    _ => {}
                }
                false
            });
        }
        let fields = json!({
            "history_incomplete":incomplete,"snapshot_stale":stale || (active && source.is_some_and(|s|s[2]==true)),
            "counter_integrity":if unknown{"unknown"}else{"known"},"risk_operations_blocked":false,
            "incomplete_instances":gaps,"incomplete_instances_total":total,
            "counter_recovery":unknown.then_some("historical_gap_retained"),
            "saved_policy":request["saved_policy"],"saved_fingerprint":saved_id,
            "incomplete":incomplete || frame["incomplete"]==true || frame["status"]=="incomplete",
            "stale":stale || frame["status"]=="incomplete","pending_policy":pending,
            "actual_policy":actual,"actual_fingerprint":actual_id,"records":records,
            "calls":{"orders":orders,"cancels":cancels,"combined":orders+cancels},"call_limits":state["call_limits"]
        });
        frame
            .as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        Ok(frame)
    }
}

#[pymethods]
impl QuotaMonitor {
    #[new]
    fn new() -> Self {
        Self::default()
    }

    fn refresh(
        &mut self,
        py: Python<'_>,
        path: String,
        sources: BTreeMap<i64, Py<PyAny>>,
        now: i64,
        created_at: String,
        history: &Bound<'_, PyAny>,
        display: bool,
        sessions: &Bound<'_, PyAny>,
    ) -> PyResult<Py<PyAny>> {
        let sessions = crate::control_policy_python::input(sessions)?;
        let sources: BTreeMap<i64, Value> = sources
            .into_iter()
            .map(|(id, rows)| Ok((id, crate::control_policy_python::input(rows.bind(py))?)))
            .collect::<PyResult<_>>()?;
        let rows = |id: &i64| {
            sources
                .get(id)
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or_default()
        };
        let inputs = py
            .detach(|| control_monitor_inputs(&path, &sessions))
            .map_err(raise)?;
        let mut requests = Vec::new();
        let mut policies = BTreeMap::new();
        for account in inputs["accounts"].as_array().unwrap() {
            let id = integer(account, "id").map_err(raise)?;
            let key = text(account, "account_control_preset").map_err(raise)?;
            let policy = parse_override(account["account_control_override"].clone())
                .and_then(|o| resolve(key.to_owned(), o.as_ref()))
                .map_err(|e| raise(invalid(e.message)))?;
            requests.push(
                self.accounts
                    .entry(id)
                    .or_default()
                    .request(account, rows(&id), now, &policy)
                    .map_err(raise)?,
            );
            policies.insert(id, policy);
        }
        self.accounts.retain(|key, _| policies.contains_key(key));
        let receipt = py
            .detach(|| {
                control_monitor_refresh(
                    &path,
                    &json!({"accounts":requests,"created_at":created_at}),
                )
            })
            .map_err(raise)?;
        let mut frames = Vec::new();
        let mut changed = Vec::new();
        for (request, state) in requests.iter().zip(receipt["data"].as_array().unwrap()) {
            let id = integer(request, "account_id").map_err(raise)?;
            let cache = self.accounts.get_mut(&id).unwrap();
            cache.acknowledge(request, &receipt).map_err(raise)?;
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
                    || live(rows(&id), latest(&state["sessions"])).is_some())
            {
                Value::Null
            } else {
                let result = history.call1((
                    policies.remove(&id).unwrap(),
                    json_to_py(py, &cache.history)?,
                    now,
                ))?;
                crate::control_policy_python::input(&result)?
            };
            let frame = cache
                .render(request, state, rows(&id), rules)
                .map_err(raise)?;
            if frame.as_object().unwrap().iter().any(|(key, val)| {
                !matches!(key.as_str(), "seq" | "sampled_at_ms") && &cache.previous[key] != val
            }) {
                changed.push(id);
            }
            cache.previous = frame.clone();
            frames.push(frame);
        }
        json_to_py(
            py,
            &json!({"frames":frames,"changed":changed,"warning_error":receipt["warning_error"],"pending_accounts":receipt["pending_accounts"]}),
        )
    }
}
