//! 在线合约资料按合约合并缺项。已保存规格只供信号查询，不能替代在线目录。
mod saved;

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axile_storage::python::json_to_py;
use prost::Message;
use pyo3::prelude::*;
use pyo3_async_runtimes::tokio::get_runtime;
use serde_json::{json, Value};
use tokio::sync::{mpsc, watch};
use tokio::time::{sleep, timeout_at, Instant};
use tokio_stream::wrappers::ReceiverStream;
use tonic::{Code, Status};

use super::proto::{
    CatalogDemand, CatalogReply, Instrument, Instruments, InstrumentsRequest, SignalParameters,
    Symbols,
};
use super::{internal, now_us, observation, Manager, Process};

pub(super) use saved::CatalogView;
pyo3::create_exception!(_core, CatalogError, pyo3::exceptions::PyException);

const UNAVAILABLE: &str = "CATALOG.UNAVAILABLE";
const TIMEOUT: &str = "CATALOG.TIMEOUT";
const MISSING: &str = "CATALOG.NOT_FOUND";
const AMBIGUOUS: &str = "CATALOG.AMBIGUOUS";

#[derive(Clone)]
struct Failure {
    code: &'static str,
    message: String,
    causes: Vec<Value>,
}

type Result<T> = std::result::Result<T, Failure>;
type Rows = HashMap<String, Instrument>;

impl Failure {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            causes: Vec::new(),
        }
    }

    fn expired() -> Self {
        Self::new(TIMEOUT, "合约资料查询超时")
    }

    fn ambiguous(symbol: &str) -> Self {
        Self::new(AMBIGUOUS, format!("合约代码存在交易所歧义: {symbol}"))
    }

    fn reply(self) -> CatalogReply {
        CatalogReply {
            error: self.message,
            reason_code: self.code.into(),
            causes_json: serde_json::to_vec(&self.causes).unwrap(),
            ..Default::default()
        }
    }

    fn python(self) -> PyErr {
        CatalogError::new_err((
            self.message,
            self.code,
            serde_json::to_vec(&self.causes).unwrap(),
        ))
    }
}

impl Instrument {
    fn key(&self) -> String {
        format!("{}.{}", self.exchange, self.symbol)
    }

    fn current(&self, date: &str) -> bool {
        self.expiry.is_empty() || self.expiry.as_str() >= date
    }

    fn specs(&self) -> bool {
        [self.multiplier, self.tick]
            .iter()
            .all(|v| v.is_some_and(|n| n.is_finite() && n > 0.0))
    }

    fn validate(&self, date: &str, specs: bool) -> Result<()> {
        if !matches!(
            self.exchange.as_str(),
            "CFFEX" | "SHFE" | "DCE" | "CZCE" | "INE" | "GFEX"
        ) || self.symbol.is_empty()
            || !matches!(self.kind.as_str(), "FUTURE" | "OPTION")
        {
            return Err(Failure::new(
                UNAVAILABLE,
                format!("无效合约标识或类型: {}", self.key()),
            ));
        }
        if (specs && !self.specs())
            || [self.multiplier, self.tick]
                .into_iter()
                .flatten()
                .any(|n| !n.is_finite() || n <= 0.)
        {
            return Err(Failure::new(
                UNAVAILABLE,
                format!("合约基础规格缺失: {}", self.key()),
            ));
        }
        if !self.current(date) {
            return Err(Failure::new(
                UNAVAILABLE,
                format!("合约已下市: {}", self.key()),
            ));
        }
        Ok(())
    }

    pub(super) fn wire(&self) -> super::Result<Value> {
        let extra: Value = serde_json::from_slice(&self.extra_json).map_err(internal)?;
        Ok(
            json!({"exchange":self.exchange,"symbol":self.symbol,"kind":self.kind,"multiplier":self.multiplier,
            "tick":self.tick,"expiry":self.expiry,"extra":extra}),
        )
    }
}

fn lookup<'a>(rows: &'a Rows, key: &str, date: &str) -> Result<Option<&'a Instrument>> {
    if key.contains('.') {
        return Ok(rows.get(key).filter(|r| r.current(date)));
    }
    let mut candidates = rows.values().filter(|r| r.symbol == key && r.current(date));
    let first = candidates.next();
    if candidates.next().is_some() {
        return Err(Failure::ambiguous(key));
    }
    Ok(first)
}

#[derive(Clone)]
struct Source {
    name: String,
    epoch: String,
    broker: String,
    recent: String,
    enabled: bool,
    process: Arc<Process>,
    retired: watch::Receiver<()>,
}

struct Batch {
    as_of: String,
    deadline: Option<Instant>,
    source: Option<String>,
    done: watch::Sender<Option<Result<()>>>,
}

#[derive(Default)]
struct State {
    closed: bool,
    rows: Rows,
    sources: BTreeMap<i64, (Source, watch::Sender<()>)>,
    priorities: HashMap<i64, String>,
    pending: HashMap<(bool, String), Arc<Batch>>,
    tasks: VecDeque<Value>,
    sessions: HashSet<String>,
    refreshing: HashSet<String>,
    success: Option<String>,
    error: Option<String>,
}

impl State {
    fn active(&self) -> Option<&Value> {
        self.tasks.back().filter(|task| task["status"] == "running")
    }

    fn pending(&self, key: &str, specs: bool) -> Option<Arc<Batch>> {
        let now = Instant::now();
        let valid = |b: &&Arc<Batch>| b.deadline.is_none_or(|d| d > now);
        if let Some(batch) = self.pending.get(&(specs, key.to_owned())).filter(valid) {
            return Some(batch.clone());
        }
        fn local(s: &str) -> &str {
            s.split_once('.').map_or(s, |(_, v)| v)
        }
        let mut matches = self
            .pending
            .iter()
            .filter_map(|((s, k), batch)| {
                (*s == specs && (k == local(key) || (!key.contains('.') && local(k) == key)))
                    .then_some(batch)
            })
            .filter(valid);
        let batch = matches.next()?;
        matches.next().is_none().then(|| batch.clone())
    }
}

pub(super) struct Catalog {
    path: String,
    ensure: Duration,
    demand: Duration,
    source: Duration,
    refresh: Duration,
    state: Mutex<State>,
    saved: saved::Saved,
}

struct Registration<'a>(&'a Catalog, i64);
impl Drop for Registration<'_> {
    fn drop(&mut self) {
        self.0.state.lock().unwrap().sources.remove(&self.1);
    }
}

impl Catalog {
    fn register(&self, process: &Arc<Process>, demand: &CatalogDemand) -> Option<String> {
        let mut state = self.state.lock().unwrap();
        let id = process.identity.account_id;
        let recent = state.priorities.entry(id).or_default();
        if *recent < demand.last_execution {
            recent.clone_from(&demand.last_execution);
        }
        let recent = recent.clone();
        if demand.source_epoch.is_empty() {
            state.sources.remove(&id);
            return None;
        }
        if let Some((source, _)) = state.sources.get_mut(&id) {
            if source.epoch == demand.source_epoch {
                source.recent = recent;
                source.enabled = demand.enabled;
                return Some(source.name.clone());
            }
        }
        let name = format!("{}:{}", process.identity.instance_id, demand.source_epoch);
        let (tx, retired) = watch::channel(());
        state.sources.insert(
            id,
            (
                Source {
                    name: name.clone(),
                    epoch: demand.source_epoch.clone(),
                    broker: demand.broker_type.clone(),
                    enabled: demand.enabled,
                    recent,
                    process: process.clone(),
                    retired,
                },
                tx,
            ),
        );
        Some(name)
    }

    pub async fn share(self: &Arc<Self>, owner: &Manager, process: &Arc<Process>) {
        loop {
            let (tx, rx) = mpsc::channel(1);
            let stream = process
                .client
                .stream(
                    "/axile.account.v1.AccountService/ShareCatalog",
                    ReceiverStream::new(rx),
                    false,
                )
                .await;
            if let Ok(mut stream) = stream {
                let _registration = Registration(self, process.identity.account_id);
                while let Ok(Some(data)) = stream.message().await {
                    let Ok(demand) = CatalogDemand::decode(data) else {
                        break;
                    };
                    let reply = self
                        .answer(owner, process, demand)
                        .await
                        .unwrap_or_else(Failure::reply);
                    if tx.send(reply.encode_to_vec().into()).await.is_err() {
                        break;
                    }
                }
            }
            sleep(Duration::from_millis(500)).await;
        }
    }

    async fn answer(
        self: &Arc<Self>,
        owner: &Manager,
        process: &Arc<Process>,
        demand: CatalogDemand,
    ) -> Result<CatalogReply> {
        let source = self.register(process, &demand);
        if demand.symbols.is_empty() {
            if source.is_some() && demand.enabled && !demand.preheat_session.is_empty() {
                self.refresh(Some(demand.preheat_session), demand.as_of);
            }
            return Ok(CatalogReply::default());
        }
        if let Some(id) = demand.parameter_account_id {
            let peer = owner
                .current(id)
                .filter(|other| !Arc::ptr_eq(process, other))
                .ok_or_else(|| Failure::new(UNAVAILABLE, "合约参数来源账户不可用"))?;
            let parameters: SignalParameters = peer
                .call(
                    "GetSignalParameters",
                    Symbols {
                        symbols: demand.symbols,
                    },
                    Some(Duration::from_secs(60)),
                )
                .await
                .map_err(|e| Failure::new(UNAVAILABLE, e.message()))?;
            return Ok(CatalogReply {
                parameters_json: parameters.parameters_json,
                ..Default::default()
            });
        }
        self.ensure(demand, source).await
    }

    fn select(
        &self,
        source: Option<&str>,
        specs: bool,
        tried: &HashSet<String>,
        full: bool,
    ) -> Result<Option<Source>> {
        let mut state = self.state.lock().unwrap();
        if state.closed {
            return Err(Failure::new(UNAVAILABLE, "合约目录已关闭"));
        }
        let selected = state
            .sources
            .values()
            .map(|(s, _)| s)
            .filter(|s| {
                !tried.contains(&s.name)
                    && (!specs || s.broker == "ctp")
                    && source.map_or(s.enabled, |name| name == s.name)
            })
            .max_by_key(|s| (s.broker == "ctp", &s.recent))
            .cloned();
        if full {
            if let Some(s) = &selected {
                let task = state.tasks.back_mut().unwrap();
                task["source"] = json!(s.name);
                task["attempts"] = json!(task["attempts"].as_u64().unwrap() + 1);
                task["phase"] = json!("querying");
            }
        }
        Ok(selected)
    }

    async fn fetch(
        &self,
        mut source: Source,
        symbols: Option<&[String]>,
        limit: Option<Duration>,
        specs: bool,
        date: &str,
    ) -> Result<Vec<Instrument>> {
        let request = InstrumentsRequest {
            source_epoch: source.epoch,
            full: symbols.is_none(),
            symbols: symbols.unwrap_or_default().to_vec(),
        };
        let rows: Instruments = tokio::select! {
            biased;
            _=source.retired.changed()=>return Err(Failure::new(UNAVAILABLE,"合约查询来源已退出")),
            reply=source.process.call("GetInstruments",request,limit)=>reply.map_err(|s|Failure::new(
                if s.code()==Code::DeadlineExceeded {TIMEOUT}else{UNAVAILABLE},"柜台合约查询未完成"
            ))?,
        };
        if symbols.is_none() {
            self.state.lock().unwrap().tasks.back_mut().unwrap()["phase"] = json!("validating");
        }
        if rows.rows.is_empty() {
            return Err(Failure::new(MISSING, "合约查询返回空结果或合约已下市"));
        }

        for row in &rows.rows {
            row.validate(date, specs || source.broker == "ctp")?;
        }
        for key in symbols.unwrap_or_default() {
            let mut matches = rows
                .rows
                .iter()
                .filter(|r| r.symbol == *key || r.key() == *key);
            let first = matches
                .next()
                .ok_or_else(|| Failure::new(MISSING, format!("合约资料不存在: {key}")))?;
            if matches.any(|r| r != first) {
                return Err(Failure::ambiguous(key));
            }
        }
        if source.retired.has_changed().is_err() {
            return Err(Failure::new(UNAVAILABLE, "合约查询来源已退出"));
        }
        Ok(rows.rows)
    }

    async fn load(
        &self,
        symbols: Option<&[String]>,
        batch: &Batch,
        specs: bool,
    ) -> Result<(Vec<Instrument>, bool)> {
        let mut tried = HashSet::new();
        let mut causes = Vec::new();
        let mut code = None;
        loop {
            let remaining = batch
                .deadline
                .map(|d| d.saturating_duration_since(Instant::now()));
            if remaining.is_some_and(|d| d.is_zero()) {
                return Err(Failure {
                    causes,
                    ..Failure::expired()
                });
            }
            let Some(source) =
                self.select(batch.source.as_deref(), specs, &tried, symbols.is_none())?
            else {
                break;
            };
            let ctp = source.broker == "ctp";
            tried.insert(source.name.clone());
            let limit = remaining.map(|t| {
                t.min(if symbols.is_some() {
                    self.demand
                } else {
                    self.source
                })
            });
            match self
                .fetch(source, symbols, limit, specs, &batch.as_of)
                .await
            {
                Ok(rows) => return Ok((rows, ctp)),
                Err(e) => {
                    code = Some(if code.is_some_and(|old| old != e.code) {
                        "CATALOG.MIXED_FAILURE"
                    } else {
                        e.code
                    });
                    causes.push(
                        json!({"reason_code":e.code,"type":"CatalogError","message":e.message}),
                    );
                }
            }
        }
        let reason = if causes.is_empty() {
            "没有可用的已登录查询来源".to_owned()
        } else {
            causes
                .iter()
                .filter_map(|c| c["message"].as_str())
                .collect::<Vec<_>>()
                .join("; ")
        };
        Err(Failure {
            code: code.unwrap_or(UNAVAILABLE),
            message: format!("获取合约资料失败: {reason}"),
            causes,
        })
    }

    async fn publish(self: &Arc<Self>, rows: Vec<Instrument>, ctp: bool, full: bool) -> Result<()> {
        let saved = if ctp {
            saved::specs(&rows)?
        } else {
            Vec::new()
        };
        let cache: Rows = rows.into_iter().map(|r| (r.key(), r)).collect();
        {
            let mut state = self.state.lock().unwrap();
            if state.closed {
                return Err(Failure::new(UNAVAILABLE, "合约目录已关闭"));
            }
            if full {
                state.rows = cache;
            } else {
                for (key, row) in cache {
                    if row.specs() || !state.rows.get(&key).is_some_and(Instrument::specs) {
                        state.rows.insert(key, row);
                    }
                }
            }
        }
        if !saved.is_empty() {
            let catalog = self.clone();
            if let Err(err) = tokio::task::spawn_blocking(move || catalog.save(saved, "ctp"))
                .await
                .map_err(|e| Failure::new(UNAVAILABLE, e.to_string()))?
            {
                axile_storage::logging::native_event(
                    "instrument_catalog_save",
                    Default::default(),
                    "ERROR",
                    Some("failed"),
                    &[],
                    Some(err.to_string()),
                );
            }
        }
        Ok(())
    }

    fn fill(self: &Arc<Self>, keys: Vec<String>, batch: Arc<Batch>, specs: bool) {
        let catalog = self.clone();
        tokio::spawn(async move {
            let result = async {
                let (rows, ctp) = catalog.load(Some(&keys), &batch, specs).await?;
                if batch.deadline.is_some_and(|d| d <= Instant::now()) {
                    return Err(Failure::expired());
                }
                catalog.publish(rows, ctp, false).await
            }
            .await;
            let mut state = catalog.state.lock().unwrap();
            for key in keys {
                let key = (specs, key);
                if state
                    .pending
                    .get(&key)
                    .is_some_and(|b| Arc::ptr_eq(b, &batch))
                {
                    state.pending.remove(&key);
                }
            }
            batch.done.send_replace(Some(result));
        });
    }

    async fn ensure(
        self: &Arc<Self>,
        demand: CatalogDemand,
        source: Option<String>,
    ) -> Result<CatalogReply> {
        let specs = demand.require_specs;
        let timeout = demand
            .timeout
            .map(Duration::try_from_secs_f64)
            .transpose()
            .map_err(|_| Failure::expired())?
            .or_else(|| (!specs).then_some(self.ensure));
        let deadline = timeout
            .map(|t| Instant::now().checked_add(t).ok_or_else(Failure::expired))
            .transpose()?;
        let mut waited = false;
        loop {
            let mut waits = Vec::new();
            {
                let mut state = self.state.lock().unwrap();

                let mut rows = Rows::new();
                let mut missing = Vec::new();
                for key in &demand.symbols {
                    if let Some(row) =
                        lookup(&state.rows, key, &demand.as_of)?.filter(|r| !specs || r.specs())
                    {
                        rows.insert(key.clone(), row.clone());
                    } else if !missing.contains(key) {
                        missing.push(key.clone());
                    }
                }
                if missing.is_empty() {
                    return Ok(CatalogReply {
                        rows,
                        waited_for_fill: waited,
                        ..Default::default()
                    });
                }
                if demand.cache_only {
                    return Err(Failure::new(
                        MISSING,
                        format!("共享目录缺少合约资料: {}", missing.join(", ")),
                    ));
                }
                let batch = Arc::new(Batch {
                    as_of: demand.as_of.clone(),
                    source: source.clone(),
                    deadline,
                    done: watch::Sender::new(None),
                });
                let mut fresh = Vec::new();
                for key in missing {
                    let pending = state.pending(&key, specs).unwrap_or_else(|| {
                        state.pending.insert((specs, key.clone()), batch.clone());
                        fresh.push(key);
                        batch.clone()
                    });
                    if !waits.iter().any(|b| Arc::ptr_eq(b, &pending)) {
                        waits.push(pending);
                    }
                }
                if !fresh.is_empty() {
                    self.fill(fresh, batch, specs);
                }
            }
            waited = true;
            for batch in waits {
                let mut rx = batch.done.subscribe();
                let result = rx.wait_for(Option::is_some);
                let done = if let Some(deadline) = deadline {
                    timeout_at(deadline, result)
                        .await
                        .map_err(|_| Failure::expired())?
                } else {
                    result.await
                }
                .unwrap()
                .clone()
                .unwrap();
                if deadline.is_some_and(|d| d <= Instant::now()) {
                    return Err(Failure::expired());
                }
                // 共享静态资料可以复用。另一账户失败后，当前账户仍可使用自己的来源。
                if source.is_none() || batch.source == source {
                    done?;
                }
            }
        }
    }

    pub(super) async fn query(
        self: &Arc<Self>,
        id: i64,
        config: String,
        shared: bool,
        mut demand: CatalogDemand,
        use_cache: bool,
    ) -> PyResult<Value> {
        let source = self
            .state
            .lock()
            .unwrap()
            .sources
            .get(&id)
            .filter(|(s, _)| {
                s.process.identity.config_key == config
                    && s.process.alive()
                    && !s.process.stopping()
            })
            .map(|(s, _)| s.name.clone());
        let rows = if use_cache {
            demand.cache_only = source.is_none();
            if shared || source.is_some() {
                match self.ensure(demand, source).await {
                    Ok(reply) => reply.rows,
                    Err(e) if e.code == MISSING && e.causes.is_empty() => {
                        return Err(not_connected())
                    }
                    Err(e) => return Err(e.python()),
                }
            } else {
                return Err(not_connected());
            }
        } else {
            let source = source.ok_or_else(not_connected)?;
            let limit = Duration::try_from_secs_f64(demand.timeout.unwrap())
                .map_err(|_| Failure::expired().python())?;
            let deadline = Instant::now()
                .checked_add(limit)
                .ok_or_else(|| Failure::expired().python())?;
            let batch = Batch {
                as_of: demand.as_of,
                deadline: Some(deadline),
                source: Some(source),
                done: watch::Sender::new(None),
            };
            let (rows, _) = self
                .load(Some(&demand.symbols), &batch, demand.require_specs)
                .await
                .map_err(Failure::python)?;
            if deadline <= Instant::now() {
                return Err(Failure::expired().python());
            }
            let cache: Rows = rows.into_iter().map(|r| (r.key(), r)).collect();
            let mut result = Rows::new();

            for key in demand.symbols {
                let row = lookup(&cache, &key, &batch.as_of)
                    .map_err(Failure::python)?
                    .ok_or_else(|| Failure::new(MISSING, "合约资料不存在").python())?;
                result.insert(key, row.clone());
            }
            result
        };
        let mut result = json!({});
        for (key, row) in rows {
            result[key] = row.wire().map_err(super::rpc::error)?;
        }
        Ok(result)
    }

    fn refresh(self: &Arc<Self>, session: Option<String>, as_of: String) -> Value {
        let mut state = self.state.lock().unwrap();
        if state.active().is_some() {
            state.refreshing.extend(session);
            return state.tasks.back().unwrap().clone();
        }
        if session.as_ref().is_some_and(|s| state.sessions.contains(s)) {
            return json!({"task_id":null,"status":"skipped","reason":"该场目录已刷新"});
        }
        state.refreshing.extend(session);
        let task = json!({"task_id":format!("{:x}",now_us()),"status":"running","phase":"querying","created_at":observation().1,
            "finished_at":null,"error":null,"records":0,"attempts":0,"source":null});
        state.tasks.push_back(task.clone());
        let catalog = self.clone();
        get_runtime().spawn(async move {
            let batch = Batch {
                as_of,
                source: None,
                deadline: Some(Instant::now() + catalog.refresh),
                done: watch::Sender::new(None),
            };
            let result = async {
                let (rows, ctp) = catalog.load(None, &batch, false).await?;
                catalog.publish(rows, ctp, true).await
            }
            .await;
            let mut state = catalog.state.lock().unwrap();
            let now = observation().1;
            let sessions = std::mem::take(&mut state.refreshing);
            match result {
                Ok(()) => {
                    state.success = Some(now.clone());
                    state.error = None;
                    state.sessions.extend(sessions);
                    let count = state.rows.len();
                    let task = state.tasks.back_mut().unwrap();
                    task["status"] = json!("succeeded");
                    task["phase"] = json!("ready");
                    task["records"] = json!(count);
                }
                Err(e) => {
                    state.error = Some(e.message.clone());
                    let task = state.tasks.back_mut().unwrap();
                    task["status"] = json!("failed");
                    task["phase"] = json!("failed");
                    task["error"] = json!(e.message);
                }
            }
            state.tasks.back_mut().unwrap()["finished_at"] = json!(now);
            if state.tasks.len() > 100 {
                state.tasks.pop_front();
            }
        });
        task
    }

    pub fn close(&self) {
        let mut state = self.state.lock().unwrap();
        state.closed = true;
        state.sources.clear();
        drop(state);
        self.saved.close();
    }
}

fn not_connected() -> PyErr {
    super::rpc::error(Status::failed_precondition(
        "账户目录会话尚未就绪，请先连接账户",
    ))
}
