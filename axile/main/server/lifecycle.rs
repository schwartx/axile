//! 账户配置提交和进程切换共用 Supervisor 的账户锁。HTTP 断开不能打断已开始的写入与收尾。
mod schedule;

use crate::supervisor::server::params::Input;
use std::{collections::HashSet, sync::Mutex};

use axile_storage::server as db;
use axum::{
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::Response,
    routing::{get, post},
    Json, Router,
};
use serde::Deserialize;
use serde_json::{json, Value};

use super::{now, raw_json, App, Error, Params, Result, Service};

pub(super) fn routes() -> Router<App> {
    Router::new()
        .route("/account/", post(create))
        .route("/account/{account_id}", get(info).delete(delete))
        .route("/account/{account_id}/copy", post(copy))
        .route("/account/{account_id}/restart", post(restart))
        .route("/account/{account_id}/archive", post(archive))
        .route("/account/{account_id}/restore", post(restore))
        .route("/account/{account_id}/next_run_time", get(schedule::next))
        .route("/account/schedule-preview", post(schedule::preview))
}

#[derive(Hash, PartialEq, Eq, Clone, Copy)]
enum Refresh {
    Account(i64),
    Portfolio(i64),
}

#[derive(Default)]
pub(super) struct RefreshLocks(Mutex<HashSet<Refresh>>);

pub(super) struct RefreshGuard<'a> {
    locks: &'a RefreshLocks,
    keys: [Option<Refresh>; 2],
}

impl Drop for RefreshGuard<'_> {
    fn drop(&mut self) {
        let mut held = self.locks.0.lock().unwrap();
        for key in self.keys.iter().flatten() {
            held.remove(key);
        }
    }
}

impl Service {
    /// 组合刷新同时占用关联账户。检查执行回执后，两个占位一起取得或放弃。
    pub(super) async fn try_refresh(
        &self,
        account: Option<i64>,
        portfolio: Option<i64>,
    ) -> Result<Option<RefreshGuard<'_>>> {
        if let Some(id) = account {
            let receipts = self
                .operation(axile_storage::account::open, json!({"account_id": id}))
                .await?;
            if receipts.as_array().is_some_and(|rows| !rows.is_empty()) {
                return Ok(None);
            }
        }
        let keys = [
            account.map(Refresh::Account),
            portfolio.map(Refresh::Portfolio),
        ];
        let mut held = self.refresh.0.lock().unwrap();
        if keys.iter().flatten().any(|key| held.contains(key)) {
            return Ok(None);
        }
        held.extend(keys.into_iter().flatten());
        Ok(Some(RefreshGuard {
            locks: &self.refresh,
            keys,
        }))
    }

    async fn account_fields(&self) -> Result<Value> {
        Ok(self.plugins().await?["public_fields"].clone())
    }

    async fn public_account(&self, account: Value, mut request: Value) -> Result<Json<Value>> {
        request["live_sessions"] = self.manager()?.sessions();
        request["account"] = account;
        Ok(Json(self.operation(db::account_public, request).await?))
    }

    async fn created(
        &self,
        account: Value,
        fields: Value,
        prepared: Option<tokio::process::Child>,
    ) -> Result<(StatusCode, Json<Value>)> {
        if account["archived_at"].is_null() {
            let id = account["id"].as_i64().unwrap();
            let manager = self.manager()?;
            let slot = manager.slot(id);
            let _gate = slot.gate.lock().await;
            manager.ensure(id, &slot, prepared).await;
        }
        Ok((
            StatusCode::CREATED,
            self.public_account(account, fields).await?,
        ))
    }
}

async fn info(State(app): State<App>, Path(id): Path<String>) -> Result<Response> {
    // 此路径的 DELETE 允许一般路径参数，GET 仅匹配十进制 ID。
    let id = super::params::decimal_id(&id).ok_or_else(|| Error::new(405, "Method Not Allowed"))?;
    let manager = app.manager()?;
    let mut request = app.account_fields().await?;
    request["live_sessions"] = manager.sessions();
    request["account_id"] = id.into();
    Ok(raw_json(
        app.operation(db::account_info_json, request).await?,
    ))
}

async fn prepare(
    app: &App,
    mut account: Value,
    replay: bool,
    copy: bool,
) -> Result<(Value, Value)> {
    let path = app.database()?;
    let default = app.config["default_account_notification_code"]
        .as_str()
        .unwrap()
        .to_owned();
    tokio::task::spawn_blocking(move || {
        let fields = crate::runtime::prepare_creation(&path, &mut account, replay, copy, &default)
            .map_err(|e| Error::invalid(e.message))?;
        Ok((account, fields))
    })
    .await?
}

fn check_preset(account: &Value) -> Result<()> {
    db::ensure_compatible(
        account["account_control_preset"].as_str().unwrap(),
        account["broker_type"].as_str().unwrap(),
    )
    .map_err(|e| Error::invalid(json!(e)))
}

async fn create(
    State(app): State<App>,
    headers: HeaderMap,
    Input(body): Input<Value>,
) -> Result<(StatusCode, Json<Value>)> {
    app.manager()?;
    let key = headers
        .get("idempotency-key")
        .map(|key| key.to_str().map_err(|_| Error::invalid("无效的创建请求键")))
        .transpose()?
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let existing = if let Some(key) = &key {
        app.operation(db::account_create_replay, json!({"idempotency_key": key}))
            .await?
    } else {
        Value::Null
    };
    let (mut account, algorithms) = prepare(&app, body, !existing.is_null(), false).await?;
    let fields = app.account_fields().await?;
    if !existing.is_null() {
        return app.created(existing, fields, None).await;
    }
    if let Some(code) = account["execution_notification_code"].as_str() {
        if account["execution_notification_code"] != app.config["default_account_notification_code"]
        {
            super::notifications::validate_notification(&app, code).await?;
        }
    }
    let (products, child) = app.prepare_algorithms(algorithms).await?;
    account["product_algorithms"] = products;
    check_preset(&account)?;
    if account["broker_type"] == "rebalance_signal"
        && (account["initial_deposit"].is_null()
            || account["initial_deposit"]["amount"].as_f64()
                != account["account_config"]["manual_assets"]["total_asset"].as_f64())
    {
        return Err(Error::invalid("虚拟柜台期初入金必须与期初权益一致"));
    }
    app.jobs
        .in_flight
        .clone()
        .spawn(async move {
            let mut result = app
                .operation(
                    db::account_create,
                    json!({"account":account, "idempotency_key":key, "now":now()}),
                )
                .await?;
            let account = result["account"].take();
            app.jobs.notify(account["id"].as_i64().unwrap());
            app.created(account, fields, Some(child)).await
        })
        .await?
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CopyAccount {
    name: String,
}

async fn copy(
    State(app): State<App>,
    Path(id): Path<i64>,
    Input(body): Input<CopyAccount>,
) -> Result<(StatusCode, Json<Value>)> {
    let name = body.name.trim();
    if name.is_empty() {
        return Err(Error::invalid("新账户名称不能为空"));
    }
    let fields = app.account_fields().await?;
    let gate = app.manager()?.slot(id).gate.clone().lock_owned().await;
    let source = app.account(id).await?;
    if source["is_started"] == true {
        return Err(Error::new(409, "请先暂停来源账户的自动调度"));
    }
    check_preset(&source)?;
    let mut draft = db::copy_settings(&source);
    draft["name"] = json!(name);
    draft["is_started"] = json!(false);
    draft["replay_recording_enabled"] = json!(false);
    let (account, algorithms) = prepare(&app, draft, false, true).await?;
    let (_, child) = app.prepare_algorithms(algorithms).await?;
    let config = &account["account_config"];
    let request = json!({"account_id":id, "name":name, "source_updated_at":source["updated_at"], "account_config":config, "now":now()});
    app.jobs
        .in_flight
        .clone()
        .spawn(async move {
            let account = app.operation(db::account_copy, request).await?;
            drop(gate);
            app.created(account, fields, Some(child)).await
        })
        .await?
}

async fn restart(State(app): State<App>, Path(id): Path<i64>, q: Params) -> Result<StatusCode> {
    let instance = q.required("instance_id")?.to_owned();
    let slot = app.manager()?.slot(id);
    let gate = slot.gate.clone().lock_owned().await;
    app.jobs
        .in_flight
        .clone()
        .spawn(async move {
            let _gate = gate;
            let process = slot
                .current()
                .filter(|p| p.identity.instance_id == instance)
                .ok_or_else(|| Error::new(409, "账户进程已切换，请刷新连接详情"))?;
            process.stop.send_replace(Some(true));
            app.manager()?.start(id, &slot, None).await?;
            Ok(StatusCode::NO_CONTENT)
        })
        .await?
}

async fn archive(State(app): State<App>, Path(id): Path<i64>) -> Result<Json<Value>> {
    set_archived(app, id, true).await
}

async fn restore(State(app): State<App>, Path(id): Path<i64>) -> Result<Json<Value>> {
    set_archived(app, id, false).await
}

async fn set_archived(app: App, id: i64, archived: bool) -> Result<Json<Value>> {
    let slot = app.manager()?.slot(id);
    let fields = app.account_fields().await?;
    let gate = slot.gate.clone().lock_owned().await;
    app.jobs
        .in_flight
        .clone()
        .spawn(async move {
            let _gate = gate;
            let _refresh = app
                .try_refresh(Some(id), None)
                .await?
                .ok_or_else(|| Error::new(409, "账户正在执行或刷新，请结束后再归档或恢复"))?;
            let account = app
                .operation(
                    db::account_archive,
                    json!({"account_id":id, "archived":archived, "now":now()}),
                )
                .await?;
            let manager = app.manager()?;
            if archived {
                manager.stop(&slot, true).await?;
            } else {
                manager.ensure(id, &slot, None).await;
            }
            app.public_account(account, fields).await
        })
        .await?
}

async fn delete(State(app): State<App>, Path(id): Path<i64>) -> Result<Json<Value>> {
    let slot = app.manager()?.slot(id);
    let gate = slot.gate.clone().lock_owned().await;
    app.jobs
        .in_flight
        .clone()
        .spawn(async move {
            let _gate = gate;
            app.operation(db::account_delete, json!({"account_id":id}))
                .await?;
            app.manager()?.stop(&slot, true).await?;
            Ok(Json(json!({"message":"成功删除账户"})))
        })
        .await?
}
