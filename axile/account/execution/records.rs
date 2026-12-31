//! 执行回执只记录已发生的事实。重启不从回执恢复交易命令。
use super::{db, Account, Error, Result};
use crate::runtime::trace::Operation;
use axile_accounting::conclusion;
use serde_json::{json, Value};
use uuid::Uuid;

fn record(row: &Value, result: Value, success: bool, at: &str) -> Value {
    json!({
        "account_id":row["account_id"], "execution_id":row["execution_id"],
        "raw_result":result,"is_success":i64::from(success),"created_at":at,
        "input_id":Uuid::new_v4().to_string(),"result_input_id":Uuid::new_v4().to_string()
    })
}

fn termination(row: &Value, reason: &Value, mode: &str, at: &str, interrupted: bool) -> Value {
    json!({
        "execution_kind":row["kind"],"outcome":"terminated","task_status":"TERMINATED",
        "termination":{
            "reason":reason,"mode":mode,"trigger":"operator",
            "requested_at":if interrupted { row["cancel_requested_at"].clone() } else {json!(at)},
            "acked_at":null,"finished_at":at,"cancel_attempted":false,"cancel_failed_order_ids":[],
            "forced":interrupted,"cancel_unconfirmed":interrupted && mode=="cancel_pending",
            "cancel_details":{},"cancel_outcomes":{}
        }
    })
}

// 操作员备注来自请求。只接受短业务说明和简短编号，不转录异常、链接或配置。
fn operator_note(reason: &Value) -> Option<&str> {
    let note = reason.as_str()?.trim();
    if note.is_empty() || note.len() > 192 {
        return None;
    }
    if !note
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '一'..='鿿' | ' ' | '，' | '。' | '、'))
        || note
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|word| word.len() > 12)
        || !note.chars().any(char::is_alphabetic)
    {
        return None;
    }
    let label = note
        .to_ascii_lowercase()
        .replace([' ', '，', '。', '、'], "");
    let sensitive = [
        "密码",
        "密钥",
        "口令",
        "凭证",
        "令牌",
        "签名",
        "会话",
        "授权码",
        "验证码",
        "password",
        "passwd",
        "pwd",
        "secret",
        "token",
        "key",
        "auth",
        "bearer",
        "credential",
        "signature",
        "session",
        "cookie",
    ];
    (!sensitive.iter().any(|key| label.contains(key))).then_some(note)
}

impl Account {
    fn trace_termination(&self, row: &Value, stop: &Value) {
        let Some(key) = row["execution_id"].as_str() else {
            return;
        };
        // 启动前取消和恢复收尾可能在其他操作中发生。按原执行归属，不能记到终止 RPC 上。
        let op = Operation::current()
            .filter(|op| op.id() == key && op.account() == self.account_id)
            .unwrap_or_else(|| Operation::new(self.account_id, key.to_owned(), "execution"));
        op.run(|| {
            let trigger = stop["trigger"].as_str();
            let mode = stop["mode"].as_str();
            let forced = stop["forced"].as_bool();
            let cancel_unconfirmed = stop["cancel_unconfirmed"].as_bool();
            // @trace $执行终止
            trace!(trigger, forced);
            if trigger == Some("operator") {
                if let Some(note) = operator_note(&stop["reason"]) {
                    // @trace 终止原因：{note}
                    trace!(note);
                }
            }
            // @trace $终止撤单
            trace!(mode, cancel_unconfirmed);
        });
    }

    pub(super) fn open_receipts(&self) -> Result<Vec<Value>> {
        let rows = db::open(&self.path, &json!({"account_id":self.account_id}))?;
        Ok(rows.as_array().unwrap().clone())
    }

    pub(in crate::runtime) fn recover(&self) -> Result<()> {
        for row in self.open_receipts()? {
            if row["status"] == "TERMINATING" {
                self.finish_termination(&row, None)?;
            } else {
                self.finish(
                    &row,
                    json!({"interrupt_reason":"process_interrupted",
                    "outcome_reason":"process_interrupted","execution_kind":row["kind"]}),
                    Some("上次执行中断，未自动续跑"),
                    None,
                )?;
            }
        }
        Ok(())
    }

    pub(super) fn cancel_receipt(
        &self,
        row: &Value,
        reason: Option<&str>,
        mode: &str,
    ) -> Result<Value> {
        let at = self.clock.now();
        let before_start = row["started_at"].is_null().then(|| {
            record(
                row,
                termination(row, &json!(reason), mode, &at, false),
                false,
                &at,
            )
        });
        let state = db::cancel(
            &self.path,
            &json!({"execution_id":row["execution_id"],"now":at,
            "reason":reason,"mode":mode,"record":before_start}),
        )?;
        if state["status"] == "TERMINATED" && state["started_at"].is_null() {
            if let Some(request) = before_start {
                self.trace_termination(row, &request["raw_result"]["termination"]);
            }
        }
        Ok(state)
    }

    pub(super) fn finish_termination(&self, row: &Value, feedback: Option<&Value>) -> Result<()> {
        let at = self.clock.now();
        let mode = row["terminate_mode"].as_str().unwrap_or("graceful");
        let mut result = termination(row, &row["cancel_reason"], mode, &at, true);
        if let Some(feedback) = feedback {
            let fields = &mut result["termination"];
            fields["forced"] = json!(false);
            fields["cancel_unconfirmed"] = json!(false);
            for field in [
                "reason",
                "mode",
                "trigger",
                "acked_at",
                "forced",
                "cancel_attempted",
                "cancel_failed_order_ids",
                "cancel_unconfirmed",
                "cancel_details",
                "cancel_outcomes",
            ] {
                if !feedback[field].is_null() {
                    fields[field] = feedback[field].clone();
                }
            }
            if let Some(raw) = feedback.get("raw_result").filter(|v| v.is_object()) {
                let mut partial = raw.clone();
                partial["outcome"] = json!("terminated");
                let mut request = record(row, partial, false, &at);
                request["stage_only"] = json!(true);
                db::persist_execution_state(&self.path, &request)?;
            }
        }
        let mut request = record(row, result, false, &at);
        if request["raw_result"]["termination"]["trigger"] == "timeout" && self.notify_timeout {
            let key = row["execution_id"].as_str().unwrap();
            let reason = request["raw_result"]["termination"]["reason"]
                .as_str()
                .unwrap_or("");
            let message = format!("执行被总超时终止（execution_id={key}）：{reason}");
            request["timeout_notification"] = json!({
                "event_id":format!("system:{key}:execution_timeout"),"event_type":"execution_timeout",
                "execution_id":key,"occurred_at":at,"is_test":false,
                "account":{"id":self.account_id,"name":self.config.lock().unwrap()["name"]},
                "error":{"type":"RuntimeError","message":message}
            });
        }
        self.commit(&mut request)?;
        self.trace_termination(row, &request["raw_result"]["termination"]);
        Ok(())
    }

    pub(super) fn finish(
        &self,
        row: &Value,
        mut result: Value,
        error: Option<&str>,
        facts: Option<&Value>,
    ) -> Result<()> {
        let scope = if error.is_some() {
            evidence(&result).scope(
                result["symbol_results"]
                    .as_object()
                    .into_iter()
                    .flat_map(|rows| rows.values())
                    .map(|r| Some(evidence(r))),
            )
        } else {
            None
        };
        let task = conclusion::task_status(false, error.is_none(), scope);
        if task != "FAILED" || result["task_status"].is_null() {
            result["task_status"] = json!(task);
        }
        if let Some(message) = error {
            let data = result.as_object_mut().unwrap();
            data.entry("status").or_insert(json!("FAILED"));
            data.entry("error").or_insert(json!(message));
            data.entry("outcome_reason").or_insert(json!(message));
        }
        if let Some(outcome) = result["status"]
            .as_str()
            .and_then(conclusion::outcome_from_status)
        {
            result["outcome"] = json!(outcome);
        }
        let mut request = record(row, result, error.is_none(), &self.clock.now());
        request["raw_input"] = json!(facts);
        self.commit(&mut request)
    }

    pub(super) fn commit(&self, request: &mut Value) -> Result<()> {
        loop {
            db::await_execution_trades(&self.path, request)?;
            let result = {
                // 等待期间可以正常接管。提交时只保留尚未被接管且持仓未变的合约。
                let _guard = if request["resident_bases"]
                    .as_array()
                    .is_some_and(|v| !v.is_empty())
                {
                    let run = request["execution_id"]
                        .as_str()
                        .ok_or_else(|| Error::invalid("底仓缺少执行编号"))?
                        .to_owned();
                    let bases = request["resident_bases"].as_array_mut().unwrap();
                    let guard = self.guard_base_publication(&run, bases)?;
                    self.retain_settled_bases(bases);
                    Some(guard)
                } else {
                    None
                };
                db::commit_execution_state(&self.path, request)
            };
            match result {
                Ok(_) => return Ok(()),
                Err(error) if error.code == "EXECUTION_WRITE_BUSY" => {
                    self.clock.sleep(std::time::Duration::from_secs(1))
                }
                Err(error) => return Err(error.into()),
            }
        }
    }
}

fn evidence(row: &Value) -> conclusion::Evidence {
    conclusion::Evidence {
        status: row["status"].as_str().unwrap_or("").to_owned(),
        closed: row["reason_code"] == conclusion::CLOSED,
        traded: ["orders", "trades"]
            .iter()
            .any(|key| row[key].as_array().is_some_and(|v| !v.is_empty())),
    }
}

impl Account {
    pub(super) fn stage_result(
        &self,
        row: &Value,
        facts: &Value,
        mut raw: Value,
        elapsed: f64,
        notification: Value,
    ) -> Result<(Value, String)> {
        let key = &row["execution_id"];
        let status = raw["status"]
            .as_str()
            .ok_or_else(|| Error::invalid("缺少执行状态"))?
            .to_string();
        raw["execution_kind"] = row["kind"].clone();
        raw["broker_type"] = json!(self.plugin.id());
        raw["execution_time"] = json!(elapsed);
        raw["success"] = json!(conclusion::success(&status));
        raw["outcome"] = json!(conclusion::outcome_from_status(&status)
            .ok_or_else(|| Error::invalid("无效执行状态"))?);
        let fields = if facts["server_notification"] == true {
            self.notification(facts, notification, &raw["account_assets"])
        } else {
            Value::Null
        };
        let bases = raw.as_object_mut().and_then(|r| r.remove("resident_bases"));
        let request = json!({"account_id":self.account_id,"execution_id":key,"created_at":self.clock.now(),"raw_result":raw});
        let staged = axile_storage::stage_execution(&self.path, request)?;
        Ok((
            json!({"account_id":self.account_id,"execution_id":key,
            "staged_id":staged["record_id"],"notification":fields,"resident_bases":bases}),
            staged["status"].as_str().unwrap().to_owned(),
        ))
    }

    fn notification(&self, facts: &Value, snapshot: Value, assets: &Value) -> Value {
        let mut inputs = json!({});
        for name in [
            "broker_type",
            "curr_target",
            "target_mode",
            "last_target",
            "algorithm",
            "symbol_algorithms",
            "product_algorithms",
            "trade_rules",
            "futures_close_policy",
            "forbidden_symbols",
            "risk_symbols",
            "execution_timeout",
            "feishu_account",
        ] {
            if let Some(value) = facts.get(name) {
                inputs[name] = value.clone();
            }
        }
        let mut current = self
            .ledger
            .notification_assets(assets, &snapshot)
            .unwrap_or_else(|_| assets.clone());
        if let Some(data) = current.as_object_mut() {
            data.remove("raw");
            for position in data
                .get_mut("positions")
                .and_then(Value::as_array_mut)
                .into_iter()
                .flatten()
            {
                if let Some(row) = position.as_object_mut() {
                    row.remove("raw");
                }
            }
        }
        json!({"inputs":inputs,"assets":current,"now":self.clock.now(),"account_mark":self.broker_state().ok().flatten().map(|s| s.account_mark)})
    }
}
