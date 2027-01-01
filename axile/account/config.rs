//! 已受理的配置依次落库。浏览器关闭不撤销保存，交易和人工撤单都结束后才切换配置。
mod patch;
use super::{db, id, pb, Account, Error, Result, Topic};
pub use patch::prepare_creation;
use serde_json::{json, Value};
use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::{watch, Notify};

#[derive(Default)]
struct Queue {
    waiting: VecDeque<(String, Value, Value)>,
    receipts: HashMap<String, watch::Sender<Option<Value>>>,
    retiring: Option<String>,
    running: bool,
}

#[derive(Default)]
pub(super) struct Updates {
    queue: Mutex<Queue>,
    delivered: Notify,
}

impl Updates {
    pub fn pending(&self) -> bool {
        self.queue.lock().unwrap().running
    }

    // 更换连接配置时，原进程先停用交易资源，只为已经提交的那次修改留出取回回执的时间。
    pub async fn drain(&self) {
        if self.queue.lock().unwrap().retiring.is_some() {
            // 客户端可能已经离开，不能让它阻止新进程接管。
            let _ = tokio::time::timeout(Duration::from_secs(2), self.delivered.notified()).await;
        }
    }
}

// serde_json 会把非有限浮点数变为 null，而 null 可以清空配置。
fn finite(field: &axile_storage::quota::Field) -> bool {
    use axile_storage::quota::field::Kind;
    match &field.kind {
        Some(Kind::Decimal(n)) => n.is_finite(),
        Some(Kind::List(list)) => list.items.iter().all(finite),
        Some(Kind::Object(object)) => object.fields.values().all(finite),
        _ => true,
    }
}

impl Account {
    pub(super) fn update_config(
        self: &Arc<Self>,
        request: pb::ConfigUpdate,
    ) -> Result<pb::ConfigReceipt> {
        let repair = self.repair.lock().unwrap();
        if !self.active() || repair.active() {
            return Err(Error::busy("账户正在停止或修复历史数据"));
        }
        let patch = request
            .patch
            .ok_or_else(|| Error::invalid("配置必须是对象"))?;
        if !patch.fields.values().all(finite) {
            return Err(Error::invalid("配置数值无效"));
        }
        let patch = serde_json::to_value(patch)?;
        let version = self.config.lock().unwrap()["updated_at"].clone();
        let mut queue = self.updates.queue.lock().unwrap();
        let deferred = queue.running
            || self.slot.try_lock().is_err()
            || self.orders.try_lock().is_err()
            || self.terminating.try_lock().is_err();
        let request_id = super::trace::Operation::current()
            .filter(|op| op.kind() == "config")
            .map_or_else(id, |op| op.id().to_owned());
        queue
            .receipts
            .insert(request_id.clone(), watch::channel(None).0);
        queue
            .waiting
            .push_back((request_id.clone(), patch, version));
        if !queue.running {
            queue.running = true;
            tokio::spawn(self.clone().apply_updates());
        }
        Ok(pb::ConfigReceipt {
            request_id,
            deferred,
        })
    }

    async fn apply_updates(self: Arc<Self>) {
        loop {
            let (key, data, version) = {
                let mut queue = self.updates.queue.lock().unwrap();
                let Some(job) = queue.waiting.pop_front() else {
                    queue.running = false;
                    self.wake();
                    return;
                };
                job
            };
            let slot = self.slot.clone().lock_owned().await;
            let orders = self.orders.clone().lock_owned().await;
            let termination = self.terminating.clone().lock_owned().await;
            let operation = super::trace::Operation::new(self.account_id, key.clone(), "config");
            let saved = operation
                .scope(self.blocking(move |a| {
                    let _locks = (slot, orders, termination);
                    a.save_config(data, version)
                }))
                .await;
            let (result, retire) = match saved {
                Ok(result) => result,
                Err(e)
                    if e.code == tonic::Code::InvalidArgument
                        || matches!(
                            e.reason(),
                            Some("ACCOUNT_CONFLICT" | "PORTFOLIO_NOT_FOUND")
                        ) =>
                {
                    operation.run(|| {
                        // @trace 配置未通过校验或已有其他修改，未保存
                        trace!(e.code, reason = e.reason());
                    });
                    (json!({"error":e.message}), false)
                }
                Err(_) => {
                    operation.run(|| {
                        // @trace 账户配置保存结果未确认
                        trace!()
                    });
                    (json!({"error":"保存结果未确认，请刷新账户核对"}), false)
                }
            };
            {
                let mut queue = self.updates.queue.lock().unwrap();
                if retire {
                    queue.retiring = Some(key.clone());
                }
                queue.receipts[&key].send_replace(Some(result));
            }
            let account = Arc::downgrade(&self);
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(60)).await;
                if let Some(account) = account.upgrade() {
                    account.updates.queue.lock().unwrap().receipts.remove(&key);
                }
            });
            if retire {
                self.stop(false);
            }
        }
    }

    pub(super) async fn wait_config(&self, request: pb::ConfigReceipt) -> Result<Value> {
        let expired = || Error::missing("账户配置回执已失效");
        let mut receipt = {
            let queue = self.updates.queue.lock().unwrap();
            if queue.retiring.as_ref() != Some(&request.request_id) {
                self.require_active()?;
            }
            queue
                .receipts
                .get(&request.request_id)
                .ok_or_else(expired)?
                .subscribe()
        };
        let result = receipt
            .wait_for(Option::is_some)
            .await
            .map_err(|_| expired())?
            .clone()
            .unwrap();
        let mut queue = self.updates.queue.lock().unwrap();
        queue.receipts.remove(&request.request_id);
        if queue.retiring.as_ref() == Some(&request.request_id) {
            queue.retiring = None;
            self.updates.delivered.notify_one();
        }
        Ok(result)
    }

    fn save_config(&self, mut patch: Value, version: Value) -> Result<(Value, bool)> {
        self.require_active()?;
        let current = self.config.lock().unwrap().clone();
        let accept = patch
            .as_object_mut()
            .and_then(|p| p.remove("accept_positions"))
            .unwrap_or_default();
        let dependent = patch::prepare(
            self.strategy.forms.as_ref(),
            &current,
            &mut patch,
            self.uses_catalog(),
        )?;
        self.check_handoff(&current, &patch, &accept)?;
        let _gate = self.host.gate.blocking_write();
        let data = patch.as_object().unwrap();
        if data.get("broker_type").unwrap_or(&current["broker_type"]) == "rebalance_signal"
            && (data.contains_key("account_config") || data.contains_key("market"))
        {
            super::signal::validate_sources(
                data.get("account_config")
                    .unwrap_or(&current["account_config"]),
                data.get("market")
                    .unwrap_or(&current["market"])
                    .as_str()
                    .ok_or_else(|| Error::invalid("账户市场无效"))?,
            )?;
        }
        if data.contains_key("broker_type") || data.contains_key("account_control_preset") {
            let field = |key: &str| data.get(key).unwrap_or(&current[key]).as_str().unwrap();
            if let Err(error) =
                db::ensure_compatible(field("account_control_preset"), field("broker_type"))
            {
                // @trace 账户控制预设未通过交易接口校验，未保存
                trace!(
                    preset = field("account_control_preset"),
                    broker = field("broker_type")
                );
                return Ok((json!({"error":error}), false));
            }
        }
        let changed = |names: &[&str]| names.iter().any(|k| data.contains_key(*k));
        let scheduling = changed(&[
            "decision",
            "is_started",
            "cron_expr",
            "supplement",
            "broker_options",
            "portfolio_id",
            "market",
        ]);
        let recording = changed(&["replay_recording_enabled"]);
        let target = changed(&["portfolio_id", "market", "account_config"]);
        let mut request = self.public_fields.clone();
        request["account_id"] = json!(self.account_id);
        request["instance_id"] = json!(self.instance);
        request["now"] = json!(self.clock.now());
        if dependent {
            request["expected_updated_at"] = version;
        }
        request["patch"] = patch;
        let result = db::account_update(&self.path, &request)?;
        let retire = result["instance_changed"] == true;
        if retire {
            self.host.disarm();
        }
        if !retire {
            self.reload(&current, scheduling, recording, target)
                .inspect_err(|_| self.stop(false))?;
        }
        // @trace 账户配置已保存
        trace!(retire);
        Ok((json!({"account":result["account"]}), retire))
    }

    fn reload(
        &self,
        previous: &Value,
        scheduling: bool,
        recording: bool,
        target: bool,
    ) -> Result<()> {
        let config = db::account_get(&self.path, &json!({"account_id":self.account_id}))?;
        let controls = ["account_control_preset", "account_control_override"]
            .iter()
            .any(|k| previous[*k] != config[*k]);
        let close = previous["futures_close_policy"] != config["futures_close_policy"];
        // 持有交接写锁。按实际保存的配置撤回旧授权，等待额度的旧拆单也必须重新决策。
        self.residents.invalidate_where(|spec| {
            spec.role.decides()
                && (controls
                    || close
                    || match spec.contract() {
                        None => previous["trade_rules"] != config["trade_rules"],
                        Some(k) => previous["trade_rules"][k] != config["trade_rules"][k],
                    })
        });
        *self.config.lock().unwrap() = config;
        if controls {
            self.risk.policy_changed(self)?;
        }
        if scheduling {
            self.configure()?;
            self.configure_instances()?;
        }
        if recording {
            self.configure_replay();
        }
        self.notify(Topic::Basic);
        if target {
            self.notify(Topic::Target);
            self.notify(Topic::Performance);
        }
        Ok(())
    }
}
