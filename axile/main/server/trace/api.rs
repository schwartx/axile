//! Same local origin, same live-account checks as other account data.
//! Only a previously issued job id can select a pre-account validation.
use super::super::{websocket::check_origin, App, Error, Params, Result};
use super::{index, snapshot, Selection};
use axile_trace::decoder::{self, Module};
use axum::{
    extract::{Path, State},
    http::{header, HeaderMap},
    response::{IntoResponse, Response},
    routing::get,
    Json, Router,
};
use rusqlite::params;
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
};

const MAX_BLOCKS: usize = 32_768;
const PAGE_SIZE: usize = 1024 * 1024;

pub(in crate::supervisor::server) fn routes() -> Router<App> {
    Router::new()
        .route("/diagnostics", get(recent))
        .route("/diagnostics/{run}", get(page))
        .route("/diagnostics/{run}/evidence", get(evidence))
}

fn no_store(mut response: Response) -> Response {
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, "private, no-store".parse().unwrap());
    response
}

pub(in crate::supervisor::server) fn origin(headers: &HeaderMap) -> Result<()> {
    if headers
        .get("sec-fetch-site")
        .is_some_and(|v| v != "same-origin" && v != "none")
    {
        return Err(Error::new(403, "请在本机应用中查看诊断信息"));
    }
    check_origin(headers)
}

async fn authorize(app: &App, q: &Params, run: Option<&str>) -> Result<i64> {
    use crate::runtime::trace::Operation;
    let account = q
        .optional_int("account_id", Operation::PRE_ACCOUNT, i64::MAX)?
        .ok_or_else(|| Error::invalid("缺少操作归属"))?;
    if account > 0 {
        app.account(account).await?;
    } else if account == Operation::PRE_ACCOUNT
        && !run.is_some_and(|id| app.validations.owns_pre_account(id))
    {
        return Err(Error::new(404, "验证任务不存在或已过期"));
    }
    Ok(account)
}

fn root(app: &App) -> Result<PathBuf> {
    app.config["trace_root"]
        .as_str()
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .ok_or_else(|| Error::new(503, "未启用诊断记录"))
}

fn maps(app: &App) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Some(prefix) = app.config["prefix"].as_str() {
        paths.push(PathBuf::from(prefix).join("share/axile/trace"));
    }
    paths.extend(crate::broker_registry::trace_directories());
    paths
}

fn load_map(dirs: &[PathBuf], build: u128) -> Option<Module> {
    let build = format!("{build:032x}");
    let filename = format!("{build}.json");
    let mut found: Option<(Module, Vec<u8>)> = None;
    for dir in dirs {
        let path = dir.join(&filename);
        let meta = match path.symlink_metadata() {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return None,
        };
        if !meta.is_file() || meta.len() > 4 * 1024 * 1024 {
            return None;
        }
        let bytes = std::fs::read(path).ok()?;
        if let Some((_, earlier)) = &found {
            if earlier != &bytes {
                return None;
            }
            continue;
        }
        let module: Module = serde_json::from_slice(&bytes).ok()?;
        if !module.production(&build) {
            return None;
        }
        found = Some((module, bytes));
    }
    found.map(|(module, _)| module)
}

enum View {
    Summary,
    Detail,
    Full,
    Evidence { python: bool },
}

/// A short-lived, per-read catalog. No map is opened by a writer or collector.
pub(in crate::supervisor::server) struct Catalog {
    paths: Vec<PathBuf>,
    view: View,
    known: HashMap<u128, Option<Module>>,
    used: HashMap<u128, HashSet<u32>>,
    omitted: usize,
    python_omitted: usize,
}

impl Catalog {
    pub(in crate::supervisor::server) fn evidence(app: &App, python: bool) -> Self {
        Self::new(app, View::Evidence { python })
    }

    // 同一批次复用映射缓存，过滤计数和实际交付的构建标识按操作分开。
    pub(in crate::supervisor::server) fn take_coverage(&mut self) -> (Vec<String>, usize, usize) {
        let mut builds: Vec<_> = self
            .used
            .drain()
            .map(|(id, _)| format!("{id:032x}"))
            .collect();
        builds.sort();
        (
            builds,
            std::mem::take(&mut self.omitted),
            std::mem::take(&mut self.python_omitted),
        )
    }

    fn new(app: &App, view: View) -> Self {
        Self {
            paths: maps(app),
            view,
            known: HashMap::new(),
            used: HashMap::new(),
            omitted: 0,
            python_omitted: 0,
        }
    }

    pub(super) fn project(&mut self, data: &[u8]) -> std::io::Result<Vec<u8>> {
        decoder::project(data, |spec| {
            let module = self
                .known
                .entry(spec.build)
                .or_insert_with(|| load_map(&self.paths, spec.build));
            let Some(m) = module.as_ref().filter(|m| m.accepts(spec.site, spec.shape)) else {
                self.omitted += 1;
                return false;
            };
            let keep = match self.view {
                View::Summary => m.has_summary(spec.site),
                View::Detail => m.has_message(spec.site) || m.python_exception(spec.site),
                View::Full => true,
                View::Evidence { python: false } if m.python_exception(spec.site) => {
                    self.python_omitted += 1;
                    false
                }
                View::Evidence { .. } => true,
            };
            if keep {
                self.used.entry(spec.build).or_default().insert(spec.site);
            }
            keep
        })
    }

    fn into_maps(mut self) -> Vec<Module> {
        self.used
            .into_iter()
            .filter_map(|(build, sites)| {
                let mut module = self.known.remove(&build)??;
                module.retain_sites(&sites);
                Some(module)
            })
            .collect()
    }
}

async fn recent(State(app): State<App>, headers: HeaderMap, q: Params) -> Result<Response> {
    origin(&headers)?;
    q.only(&["account_id", "limit", "before", "after_run"])?;
    let account = authorize(&app, &q, None).await?;
    let root = root(&app)?;
    let before = q.int("before", i64::MAX, 1, i64::MAX)?;
    let after = q.get("after_run").map(str::to_owned);
    let limit = q.int("limit", 30, 1, 100)?;
    let items=tokio::task::spawn_blocking(move || -> anyhow::Result<Vec<Value>>{
        let Some(db)=snapshot(&root)? else{return Ok(Vec::new())};
        let mut query=db.prepare("SELECT run,COALESCE(MIN(NULLIF(kind,'script')),'script'),MAX(collected),MAX(seq),MIN(state),MAX(state),MAX(evicted)
             FROM (
               SELECT o.run,o.kind,c.collected,c.seq,o.state,o.evicted
               FROM trace_context o JOIN trace_part p USING(instance,ctx) JOIN trace_chunk c USING(stream,pos)
               WHERE o.account=?1 AND o.run IS NOT NULL
               UNION ALL
               SELECT o.run,'execution',c.collected,c.seq,1,o.evicted
               FROM trace_owner o JOIN trace_leg l USING(instance,leg) JOIN trace_chunk c USING(stream,pos)
               WHERE o.account=?1 AND o.run IS NOT NULL
             ) GROUP BY run HAVING MAX(seq)<?2 OR (MAX(seq)=?2 AND run>?4)
             ORDER BY MAX(seq) DESC,run LIMIT ?3")?;
        let rows=query.query_map(params![account,before,limit,after],|r|{
            Ok(json!({"run_id":r.get::<_,String>(0)?,"kind":r.get::<_,String>(1)?,
                "collected":r.get::<_,i64>(2)?,"seq":r.get::<_,i64>(3)?,
                "incomplete":r.get::<_,i64>(4)?!=1 || r.get::<_,i64>(5)?!=1 || r.get::<_,bool>(6)?}))
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }).await?.map_err(|_|Error::new(503,"诊断归档暂不可用"))?;
    Ok(no_store(Json(items).into_response()))
}

#[derive(Default)]
struct Page {
    data: Vec<u8>,
    flags: Vec<&'static str>,
    revision: String,
    next: Option<usize>,
}

struct Read {
    account: i64,
    run: String,
    root: PathBuf,
    catalog: Catalog,
    start: usize,
    revision: Option<String>,
}

impl Read {
    fn load(mut self) -> anyhow::Result<Option<Page>> {
        let mut reply = Page::default();
        let Some(db) = snapshot(&self.root)? else {
            reply.flags.push("unavailable");
            return Ok(Some(reply));
        };
        let selection = Selection::load(&db, self.account, &self.run, MAX_BLOCKS)?;
        if selection.evicted {
            reply.flags.push("expired")
        }
        if selection.uncertain {
            reply.flags.push("uncertain")
        }
        if selection.pending {
            reply.flags.push("incomplete")
        }
        if selection.chunks.is_empty() {
            if !selection.evicted {
                reply.flags.push("unavailable")
            }
            return Ok(Some(reply));
        }
        // Reject continuation if rollover, late arrivals or binding changes
        // would cause a cursor to skip or repeat data. No long-lived DB locks.
        reply.revision.clone_from(&selection.revision);
        if self.start >= selection.chunks.len()
            || (self.start > 0 && self.revision.as_ref() != Some(&reply.revision))
        {
            return Ok(None);
        }
        let mut header = decoder::PageHeader::default();
        let mut frames = Vec::new();
        let mut missing = selection.missing;
        for (i, (stream, pos)) in selection.chunks.iter().enumerate().skip(self.start) {
            let Some(instance) = index::instance(stream) else {
                missing += 1;
                continue;
            };
            if frames.len() >= PAGE_SIZE || i - self.start >= 32 {
                reply.next = Some(i);
                break;
            }
            match selection.extract(&db, stream, *pos, &mut missing, &mut self.catalog) {
                Ok(part) if part.len() > axile_trace::MAGIC4.len() => {
                    header.streams.push((instance.to_owned(), part.len()));
                    frames.extend_from_slice(&part);
                }
                Ok(_) => (),
                Err(_) => missing += 1,
            }
        }
        drop(db);
        if selection.lost || missing > 0 {
            reply.flags.push("missing");
        }
        if self.catalog.omitted != 0 {
            reply.flags.push("map")
        }
        header.maps = self.catalog.into_maps();
        reply.data = axile_trace::compress(&header.encode(&frames)?)?;
        Ok(Some(reply))
    }
}

fn check_run(run: &str) -> Result<()> {
    if run.is_empty()
        || run.len() > 160
        || !run
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.:".contains(&b))
    {
        return Err(Error::invalid("无效的操作编号"));
    }
    Ok(())
}

async fn evidence(
    State(app): State<App>,
    headers: HeaderMap,
    Path(run): Path<String>,
    q: Params,
) -> Result<Response> {
    origin(&headers)?;
    q.only(&["account_id", "profile", "include_python_exception"])?;
    if q.required("profile")? != "internal" {
        return Err(Error::invalid("操作诊断仅支持内部诊断副本"));
    }
    check_run(&run)?;
    let account = authorize(&app, &q, Some(&run)).await?;
    let python = q.boolean("include_python_exception", false)?;
    root(&app)?;
    super::super::evidence::operation(app, headers, account, run, python).await
}

async fn page(
    State(app): State<App>,
    headers: HeaderMap,
    Path(run): Path<String>,
    q: Params,
) -> Result<Response> {
    origin(&headers)?;
    q.only(&["account_id", "start", "revision", "view"])?;
    check_run(&run)?;
    let view = match q.required("view")? {
        "summary" => View::Summary,
        "detail" => View::Detail,
        "full" => View::Full,
        _ => return Err(Error::invalid("无效的诊断视图")),
    };
    let read = Read {
        account: authorize(&app, &q, Some(&run)).await?,
        run,
        root: root(&app)?,
        catalog: Catalog::new(&app, view),
        start: q.int("start", 0, 0, MAX_BLOCKS as i64)? as usize,
        revision: q.get("revision").map(str::to_owned),
    };
    let page = tokio::task::spawn_blocking(move || read.load())
        .await?
        .map_err(|_| Error::new(503, "诊断归档不可读或超出读取上限"))?
        .ok_or_else(|| Error::new(409, "诊断记录有更新，请重新打开"))?;
    Ok(no_store(
        (
            [
                ("content-type", "application/octet-stream".to_owned()),
                ("x-axile-revision", page.revision),
                (
                    "x-axile-next",
                    page.next.map(|i| i.to_string()).unwrap_or_default(),
                ),
                ("x-axile-gaps", page.flags.join(",")),
            ],
            page.data,
        )
            .into_response(),
    ))
}

// Only the internal category and an account id from the selected route are
// propagated. Never use a URL, body, header, or the caller's correlation id.
pub(in crate::supervisor::server) fn request_scope(
    req: &axum::extract::Request,
) -> Option<crate::runtime::trace::Operation> {
    use crate::runtime::trace::Operation;
    let url = req.uri().path();
    let path = url
        .strip_prefix("/api/v1")
        .unwrap_or(url)
        .trim_end_matches('/');
    if matches!(
        req.method(),
        &http::Method::GET | &http::Method::HEAD | &http::Method::OPTIONS
    ) || path.starts_with("/diagnostics")
        || path.starts_with("/broker-validations")
        || path.ends_with("/connection-validation")
        || path.ends_with("/schedule-preview")
        || path.ends_with("/evidence")
        || path.starts_with("/python/")
        || path.starts_with("/editor/")
    {
        return None;
    }
    let account = ["/account/analysis/", "/market-data/accounts/", "/account/"]
        .into_iter()
        .find_map(|prefix| path.strip_prefix(prefix))
        .and_then(|p| p.split('/').next())
        .and_then(|v| v.parse::<i64>().ok())
        .filter(|n| *n > 0)
        .unwrap_or(0);
    let kind = if path.starts_with("/system/time-check") {
        "timecheck"
    } else if path.ends_with("/quote-test") || path.starts_with("/market-data/") {
        "market"
    } else if path.ends_with("/validate_custom_calc") {
        "trial"
    } else if path.contains("portfolio")
        || path.contains("target_snapshot")
        || path.ends_with("/rebalance_preview")
    {
        "portfolio"
    } else if path.contains("transfer") {
        "transfer"
    } else if path.contains("notification")
        || path.contains("/execution-alert/")
        || path.ends_with("/feishu/test")
    {
        "notification"
    } else if path.contains("analysis") {
        "analysis"
    } else if path.contains("replay") {
        "replay"
    } else if account > 0 {
        "account"
    } else {
        "service"
    };
    if account == 0
        && (matches!(kind, "trial" | "market") || path.ends_with("/target_snapshot/refresh"))
    {
        Some(Operation::pending(kind))
    } else {
        Some(Operation::start(account, kind))
    }
}
