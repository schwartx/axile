//! 同一接收目录断点续传。回执落盘后才向来源确认，确认成功后才释放暂存区。
use super::{storage, App, Error, Json, Plan, Result, State};
use crate::supervisor::server::params::Input;
use base64::{engine::general_purpose::STANDARD, Engine};
use chrono::DateTime;
use reqwest::{header, Client, RequestBuilder, StatusCode};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::time::{Instant, MissedTickBehavior};

fn incomplete() -> Error {
    Error::new(409, "拉取未完成，请检查来源端；源数据仅在确认后清理")
}

fn client(seconds: u64) -> Result<Client> {
    let timeout = Duration::from_secs(seconds);
    Client::builder()
        .connect_timeout(timeout)
        .read_timeout(timeout)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(Error::internal)
}

fn endpoint(source: &str, path: &str) -> String {
    format!("{}/api/v1/transfer/{path}", source.trim_end_matches('/'))
}

fn network_error(error: reqwest::Error) -> Error {
    if error.is_timeout() {
        Error::new(409, "检测超时，请检查来源端地址和网络")
    } else {
        Error::new(409, "无法连接来源端，请检查地址、端口和网络")
    }
}

async fn request_json(app: &App, request: RequestBuilder, budget: usize) -> Result<Value> {
    let read = async {
        let mut response = request
            .header(header::ACCEPT_ENCODING, "identity")
            .send()
            .await
            .map_err(network_error)?;
        if !response.status().is_success() {
            return Err(Error::new(
                409,
                format!(
                    "来源端返回 HTTP {}，请检查地址及数据传送接口",
                    response.status().as_u16()
                ),
            ));
        }
        let mut body = Vec::new();
        while let Some(data) = response.chunk().await.map_err(network_error)? {
            if body.len() + data.len() > budget {
                return Err(incomplete());
            }
            body.extend_from_slice(&data);
        }
        tokio::task::spawn_blocking(move || {
            serde_json::from_slice(&body).map_err(|_| {
                Error::new(409, "来源端未提供有效的数据传送身份，请检查地址和服务版本")
            })
        })
        .await?
    };
    app.stop
        .run_until_cancelled(read)
        .await
        .ok_or_else(incomplete)?
}

async fn identify(app: &App, client: &Client, source: &str) -> Result<String> {
    if source.is_empty() {
        return Err(Error::new(409, "请填写来源端地址"));
    }
    let requester = &app.transfer.local()?.id;
    let peer = request_json(app, client.get(endpoint(source, "identity")), 65536).await?;
    let id = peer["source_id"]
        .as_str()
        .filter(|id| !id.trim().is_empty())
        .ok_or_else(|| Error::new(409, "来源端未提供有效的数据传送身份，请检查地址和服务版本"))?;
    if id == requester.as_str() {
        return Err(Error::new(409, "来源端不能是本机"));
    }
    Ok(id.to_owned())
}

pub(super) async fn check_source(
    State(app): State<App>,
    Input(body): Input<Value>,
) -> Result<Json<Value>> {
    let plan = Plan::parse(body)?;
    let id = identify(&app, &client(5)?, &plan.source_url).await?;
    Ok(Json(json!({"source_id":id})))
}

pub(super) async fn manual(
    State(app): State<App>,
    Input(body): Input<Value>,
) -> Result<Json<Value>> {
    let plan = Plan::parse(body)?;
    app.transfer.local()?;
    app.jobs
        .in_flight
        .clone()
        .spawn(async move { receive(&app, &plan, false).await })
        .await?
        .map(Json)
        .map_err(|_| incomplete())
}

fn direct(value: &Value) -> Result<storage::Manifest> {
    let manifest = storage::Manifest::parse(value)?;
    if manifest.format != 3 {
        return Err(incomplete());
    }
    Ok(manifest)
}

async fn prepare(app: &App, client: &Client, dir: &Path, plan: &Plan) -> Result<Option<Value>> {
    let source = plan.source_url.trim_end_matches('/');
    let peer = identify(app, client, source).await?;
    let requester = app.transfer.local()?.id.clone();
    let range = plan.range();
    let request = client
        .post(endpoint(source, "move"))
        .query(&[("requester", &requester)])
        .json(&range);
    // 8192 页业务库经 Base64 编码，另含最多 16 MiB 的清单；录制单独按流下载。
    let mut report = request_json(app, request, 64 * 1024 * 1024).await?;
    if report.get("manifest").ok_or_else(incomplete)?.is_null() {
        return Ok(None);
    }
    let delivery = json!({"source_url":source, "plan":range, "manifest":report["manifest"].take()});
    let dir = dir.to_owned();
    tokio::task::spawn_blocking(move || {
        let manifest = direct(&delivery["manifest"])?;
        if manifest.source_id != peer || manifest.requester != requester {
            return Err(incomplete());
        }
        let snapshot = STANDARD
            .decode(report["database"].as_str().ok_or_else(incomplete)?)
            .map_err(|_| incomplete())?;
        let entry = &manifest.files["database.sqlite3"];
        if snapshot.len() as u64 != entry.size
            || format!("{:x}", Sha256::digest(&snapshot)) != entry.sha256
        {
            return Err(incomplete());
        }
        let path = dir.join("database.sqlite3");
        storage::reject_links(&path)?;
        let mut file = std::fs::File::create(path).map_err(Error::internal)?;
        std::io::Write::write_all(&mut file, &snapshot).map_err(Error::internal)?;
        file.sync_all().map_err(Error::internal)?;
        storage::write_json(&dir.join("state.json"), &delivery)?;
        Ok(Some(delivery))
    })
    .await?
}

async fn recording(client: &Client, url: String, path: PathBuf, size: u64) -> Result<()> {
    storage::mkdir(path.parent().unwrap())?;
    storage::reject_links(&path)?;
    let mut offset = 0;
    if path.exists() {
        offset = path.metadata().map_err(Error::internal)?.len();
        if offset == size {
            return Ok(());
        }
        if offset > size {
            storage::remove_file(&path)?;
            offset = 0;
        }
    }
    let mut request = client.get(url).header(header::ACCEPT_ENCODING, "identity");
    if offset > 0 {
        request = request.header(header::RANGE, format!("bytes={offset}-"));
    }
    let mut response = request.send().await.map_err(network_error)?;
    if !response.status().is_success() {
        return Err(incomplete());
    }
    if offset > 0
        && (response.status() != StatusCode::PARTIAL_CONTENT
            || response
                .headers()
                .get(header::CONTENT_RANGE)
                .and_then(|v| v.to_str().ok())
                != Some(format!("bytes {offset}-{}/{size}", size - 1).as_str()))
    {
        return Err(incomplete());
    }
    let mut file = tokio::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .await
        .map_err(Error::internal)?;
    while let Some(data) = response.chunk().await.map_err(network_error)? {
        if data.len() as u64 > size - offset {
            return Err(incomplete());
        }
        offset += data.len() as u64;
        file.write_all(&data).await.map_err(Error::internal)?;
    }
    if offset != size {
        return Err(incomplete());
    }
    file.flush().await.map_err(Error::internal)?;
    file.sync_all().await.map_err(Error::internal)?;
    Ok(())
}

async fn install(app: &App, staging: &Path, manifest: &Value) -> Result<Value> {
    let mut request = json!({"action":"import_direct","staging":staging,"manifest":manifest});
    let mut result = app.operation(storage::run, request.clone()).await?;
    if result["rebuild_required"] == true {
        let maintenance = app.replay.maintenance().await?;
        request["rebuild"] = json!(true);
        result = app
            .db(move |path| {
                let _maintenance = maintenance;
                storage::run(path, &request)
            })
            .await?;
    }
    if let Some(name) = result["corrupt_recording"].as_str() {
        storage::remove_file(&staging.join(name))?;
        return Err(incomplete());
    }
    Ok(result["receipt"].take())
}

pub(super) async fn quiet(app: &App) -> bool {
    match app.manager() {
        Ok(manager) => manager.schedule_idle().await.unwrap_or(false),
        Err(_) => false,
    }
}

async fn receive(app: &App, plan: &Plan, scheduled: bool) -> Result<Value> {
    let _guard = app.transfer.lock.lock().await;
    // 回执只确认一批。固定本次查询上界，直到来源返回空清单才确认取完。
    const MAX_BATCHES: u64 = 8;
    let mut range = plan.clone();
    let now = DateTime::from_timestamp_micros(crate::supervisor::now_us())
        .ok_or_else(incomplete)?
        .fixed_offset();
    if range.end.is_none_or(|end| end > now) && range.start.is_none_or(|start| start < now) {
        range.end = Some(now);
    }
    let client = client(120)?;
    let mut summary = json!({"batch":null,"batches":0,"complete":false,
        "removed_executions":0,"removed_recordings":0,"cleanup_pending":false});
    for n in 0..MAX_BATCHES {
        if scheduled && !quiet(app).await {
            summary["deferred"] = json!(true);
            break;
        }
        let result = receive_batch(app, &range, scheduled, &client).await?;
        if result["deferred"] == true {
            summary["deferred"] = json!(true);
            break;
        }
        if result["batch"].is_null() {
            summary["complete"] = json!(true);
            break;
        }
        summary["batch"] = result["batch"].clone();
        summary["batches"] = json!(n + 1);
        summary["cleanup_pending"] =
            json!(summary["cleanup_pending"] == true || result["cleanup_pending"] == true);
        for key in ["removed_executions", "removed_recordings"] {
            summary[key] = json!(summary[key]
                .as_u64()
                .unwrap_or(0)
                .saturating_add(result[key].as_u64().unwrap_or(0)));
        }
    }
    Ok(summary)
}

async fn receive_batch(app: &App, plan: &Plan, scheduled: bool, client: &Client) -> Result<Value> {
    let local = app.transfer.local()?;
    let pending = local.root.join("pull-pending.json");
    if pending.exists() {
        // 升级前未交回的离线包回执仍然属于原来源及其保留规则。
        let delivery = storage::read_json(&pending)?;
        let result = confirm(app, client, &delivery).await?;
        storage::remove_file(&pending)?;
        return Ok(result);
    }
    let dir = local.root.join("direct-receive");
    storage::mkdir(&dir)?;
    let state = dir.join("state.json");
    let mut delivery = if state.exists() {
        storage::read_json(&state)?
    } else {
        let Some(value) = prepare(app, client, &dir, plan).await? else {
            tokio::fs::remove_dir_all(&dir)
                .await
                .map_err(Error::internal)?;
            return Ok(json!({"batch":null}));
        };
        value
    };
    if delivery.get("receipt").is_none() {
        let manifest = direct(&delivery["manifest"])?;
        let roots = json!(manifest.algorithm_directories(&local.root));
        let receipt_path = local.root.join(format!("receipt-{}.json", manifest.batch));
        let receipt = if receipt_path.is_file() {
            storage::read_json(&receipt_path)?
        } else {
            let source = delivery["source_url"].as_str().ok_or_else(incomplete)?;
            for (name, entry) in manifest.files {
                if name == "database.sqlite3" {
                    continue;
                }
                if scheduled && !quiet(app).await {
                    return Ok(json!({"deferred":true}));
                }
                let mut url =
                    reqwest::Url::parse(&endpoint(source, &format!("move/{}", manifest.batch)))
                        .map_err(|_| incomplete())?;
                url.path_segments_mut()
                    .map_err(|_| incomplete())?
                    .extend(name.split('/'));
                tokio::select! {
                    _ = app.stop.cancelled() => return Err(incomplete()),
                    result = recording(client, url.into(), dir.join(name), entry.size) => result?,
                }
            }
            if scheduled && !quiet(app).await {
                return Ok(json!({"deferred":true}));
            }
            install(app, &dir, &delivery["manifest"]).await?
        };
        super::register_code(app, &manifest.source_id, roots).await?;
        delivery["receipt"] = receipt;
        storage::write_json(&state, &delivery)?;
    }
    let result = confirm(app, client, &delivery).await?;
    tokio::fs::remove_dir_all(&dir)
        .await
        .map_err(Error::internal)?;
    Ok(result)
}

async fn confirm(app: &App, client: &Client, delivery: &Value) -> Result<Value> {
    let source = delivery["source_url"].as_str().ok_or_else(incomplete)?;
    let body = json!({"receipt":delivery["receipt"], "plan":delivery["plan"]});
    let mut result = request_json(
        app,
        client.post(endpoint(source, "acknowledge")).json(&body),
        65536,
    )
    .await?;
    if !result.is_object() {
        return Err(incomplete());
    }
    result["batch"] = delivery["receipt"]["batch"].clone();
    Ok(result)
}

pub(super) async fn scheduled(app: &App) {
    let last_run = app.transfer.local.get().unwrap().root.join("last-run.json");
    let mut plans = app.transfer.plan.subscribe();
    loop {
        let plan = plans.borrow_and_update().clone();
        if plan.every_hours == 0 {
            tokio::select! {
                _ = app.stop.cancelled() => return,
                _ = plans.changed() => continue,
            }
        }
        let period = Duration::from_secs(u64::from(plan.every_hours) * 3600);
        let mut timer = tokio::time::interval_at(Instant::now() + period, period);
        timer.set_missed_tick_behavior(MissedTickBehavior::Skip);
        loop {
            let due = tokio::select! {
                _ = app.stop.cancelled() => return,
                _ = plans.changed() => break,
                due = timer.tick() => due,
            };
            if due.elapsed() > Duration::from_secs(1) {
                continue;
            }
            let result = if quiet(app).await {
                receive(app, &plan, true).await
            } else {
                Ok(json!({"deferred":true}))
            };
            if result
                .as_ref()
                .is_ok_and(|v| v["deferred"] == true || v["complete"] == false)
            {
                timer.reset_after(Duration::from_secs(60));
                continue;
            }
            let at = DateTime::from_timestamp_micros(crate::supervisor::now_us())
                .unwrap()
                .to_rfc3339();
            let summary = match result {
                Ok(result) => json!({"ok":true,"at":at,"result":result}),
                Err(_) => {
                    json!({"ok":false,"at":at,"error":"拉取未完成，源数据仅在确认后清理，请检查来源端"})
                }
            };
            if storage::write_json(&last_run, &summary).is_err() {
                // @trace 保存数据传送结果失败
                trace!();
            }
        }
    }
}
