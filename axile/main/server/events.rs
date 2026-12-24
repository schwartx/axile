//! 每个 SSE 连接按需取最新状态；逐笔提醒共用一次数据库读取。
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::convert::Infallible;
use std::sync::Mutex;
use std::time::Duration;

use async_stream::{stream, try_stream};
use axile_storage::server::{browser_notification_batch, system_notification};
use axum::{
    extract::{Path, RawQuery, State},
    http::StatusCode,
    response::{
        sse::{Event, KeepAlive, Sse},
        IntoResponse, Response,
    },
    routing::{get, post},
    Router,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::{mpsc, watch, Notify};
use tokio_stream::{Stream, StreamExt, StreamMap};
use uuid::Uuid;

use super::{App, Error, Result};

pub(super) fn routes() -> Router<App> {
    Router::new()
        .route("/events/stream", get(business))
        .route(
            "/events/stream/{stream_id}/resubscribe/{topic}",
            post(resubscribe),
        )
        .route("/events/browser-notifications", get(browser))
}

#[derive(Default)]
pub(super) struct Streams {
    streams: Mutex<HashMap<String, mpsc::Sender<Topic>>>,
    notification: watch::Sender<()>,
    browser: Mutex<Browser>,
    changed: Notify,
}

impl Streams {
    pub(super) fn changed(&self, source: &str) {
        if matches!(source, "system_notification_state" | "ready") {
            self.notification.send_replace(());
        }
        if matches!(
            source,
            "feed" | "execution_event" | "notification_event" | "ready"
        ) {
            self.changed.notify_one();
        }
    }
}

fn sse(events: impl Stream<Item = Event> + Send + 'static) -> Response {
    let stream =
        Sse::new(events.map(Ok::<_, Infallible>)).keep_alive(KeepAlive::new().text("ping"));
    ([("X-Accel-Buffering", "no")], stream).into_response()
}

#[derive(Clone, Copy, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
enum Topic {
    Control,
    TimeCheck,
    Notification,
}

async fn resubscribe(
    State(app): State<App>,
    Path((id, topic)): Path<(String, Topic)>,
) -> Result<StatusCode> {
    let streams = app.events.streams.lock().unwrap();
    if streams
        .get(&id)
        .is_some_and(|tx| tx.try_send(topic).is_ok())
    {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(Error::new(503, "事件流已关闭或队列已满"))
    }
}

struct BusinessConnection(App, String);

impl Drop for BusinessConnection {
    fn drop(&mut self) {
        self.0.events.streams.lock().unwrap().remove(&self.1);
    }
}

async fn business(State(app): State<App>) -> Result<Response> {
    app.manager()?;
    let id = Uuid::new_v4().simple().to_string();
    let (tx, mut requests) = mpsc::channel(32);
    app.events.streams.lock().unwrap().insert(id.clone(), tx);
    let connection = BusinessConnection(app.clone(), id);
    Ok(sse(stream! {
        let _connection = connection;
        yield Event::default().event("stream.ready").data(json!(_connection.1).to_string());
        let mut topics = StreamMap::new();
        for topic in [Topic::Control, Topic::TimeCheck, Topic::Notification] {
            topics.insert(topic, Box::pin(subscribe(app.clone(), topic)));
        }
        loop {
            tokio::select! {
                biased;
                _ = app.stop.cancelled() => break,
                Some(topic) = requests.recv() => {
                    // 替换时释放旧订阅，不能让旧水位的增量越过新快照。
                    topics.insert(topic, Box::pin(subscribe(app.clone(), topic)));
                }
                Some((_, event)) = topics.next() => yield event,
            }
        }
    }))
}

fn subscribe(app: App, topic: Topic) -> impl Stream<Item = Event> {
    stream! {
        loop {
            let mut frames = Box::pin(source(&app, topic));
            while let Some(frame) = frames.next().await {
                match frame {
                    Ok(event) => yield event,
                    Err(error) => {
                        let name = match topic {
                            Topic::Control => "control.error",
                            Topic::TimeCheck => "time_check.error",
                            Topic::Notification => "notification.error",
                        };
                        let message = error.1.as_str().or_else(|| error.1["message"].as_str()).unwrap_or("实时订阅失败");
                        yield Event::default().event(name).data(json!({"message": message}).to_string());
                    }
                }
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }
}

fn source(app: &App, topic: Topic) -> impl Stream<Item = Result<Event>> + '_ {
    try_stream! {
        match topic {
            Topic::Control => {
                let owner = app.manager()?;
                let mut feed = owner.quota.subscribe(owner).await?;
                while let Some((kind, data)) = feed.next().await {
                    yield Event::default().event(format!("control.{kind}")).data(data);
                }
            }
            Topic::TimeCheck => {
                let mut rx = app.time.subscribe();
                let mut name = "time_check.snapshot";
                loop {
                    let data = rx.borrow_and_update().to_string();
                    yield Event::default().event(name).data(data);
                    if rx.changed().await.is_err() { break; }
                    name = "time_check.update";
                }
            }
            Topic::Notification => {
                let mut rx = app.events.notification.subscribe();
                let mut last = None;
                loop {
                    rx.borrow_and_update();
                    let data = app.operation(system_notification, Value::Null).await?;
                    if last.as_ref() != Some(&data["finished_at"]) {
                        let name = if last.is_none() { "notification.snapshot" } else { "notification.update" };
                        last = Some(data["finished_at"].clone());
                        yield Event::default().event(name).data(data.to_string());
                    }
                    if rx.changed().await.is_err() { break; }
                }
            }
        }
    }
}

#[derive(Default)]
struct Browser {
    clients: HashMap<Uuid, Client>,
    running: bool,
}

#[derive(Serialize)]
struct Selection {
    accounts: BTreeSet<i64>,
    after: i64,
}

struct Client {
    since: i64,
    kinds: Vec<(&'static str, Selection)>,
    tx: mpsc::Sender<Vec<Event>>,
}

impl Client {
    fn deliver(&mut self, pages: &Value) -> bool {
        let mut events = Vec::new();
        for (kind, selection) in &mut self.kinds {
            let page = &pages[*kind];
            for e in page["events"].as_array().unwrap() {
                if e["seq"].as_i64().unwrap() > selection.after
                    && e["time"].as_i64().unwrap() >= self.since
                    && selection.accounts.contains(&e["id"].as_i64().unwrap())
                {
                    events.push(Event::default().data(e.to_string()));
                }
            }
            selection.after = selection.after.max(page["cursor"].as_i64().unwrap());
        }
        events.is_empty() || self.tx.try_send(events).is_ok()
    }
}

struct BrowserConnection(App, Uuid);

impl Drop for BrowserConnection {
    fn drop(&mut self) {
        let mut feed = self.0.events.browser.lock().unwrap();
        feed.clients.remove(&self.1);
        if feed.clients.is_empty() {
            self.0.events.changed.notify_one();
        }
    }
}

async fn browser(State(app): State<App>, RawQuery(query): RawQuery) -> Result<Response> {
    let invalid = || Error::invalid("请选择有效账户和通知类型");
    let mut selected = BTreeMap::<String, BTreeSet<i64>>::new();
    for (kind, id) in form_urlencoded::parse(query.as_deref().unwrap_or_default().as_bytes()) {
        if matches!(kind.as_ref(), "order" | "trade" | "execution") {
            let id = id
                .parse::<i64>()
                .ok()
                .filter(|&n| n > 0)
                .ok_or_else(invalid)?;
            selected.entry(kind.into_owned()).or_default().insert(id);
        }
    }
    if selected.is_empty() {
        return Err(invalid());
    }

    // 新连接从各类事件的当前水位开始，不回放离线期间的通知。
    let since = super::super::now_us();
    let query = selected
        .keys()
        .map(|kind| (kind.clone(), Value::Null))
        .collect();
    let heads = app
        .operation(browser_notification_batch, Value::Object(query))
        .await?;
    let kinds = ["order", "trade", "execution"]
        .into_iter()
        .filter_map(|kind| {
            let accounts = selected.remove(kind)?;
            Some((
                kind,
                Selection {
                    accounts,
                    after: heads[kind]["cursor"].as_i64().unwrap(),
                },
            ))
        })
        .collect();
    let (tx, mut rx) = mpsc::channel(16);
    let id = Uuid::new_v4();
    {
        let mut feed = app.events.browser.lock().unwrap();
        feed.clients.insert(id, Client { since, kinds, tx });
        app.events.changed.notify_one();
        if !feed.running {
            feed.running = true;
            tokio::spawn(dispatch(app.clone()));
        }
    }
    let connection = BrowserConnection(app.clone(), id);
    Ok(sse(stream! {
        let _connection = connection;
        yield Event::default().event("ready").data("{}");
        loop {
            tokio::select! {
                _ = app.stop.cancelled() => break,
                batch = rx.recv() => {
                    let Some(batch) = batch else { break };
                    for event in batch {
                        if rx.is_closed() || app.stop.is_cancelled() { return; }
                        yield event;
                    }
                }
            }
        }
    }))
}

async fn dispatch(app: App) {
    let events = &app.events;
    let mut more = false;
    loop {
        if !more {
            tokio::select! {
                _ = events.changed.notified() => (),
                _ = app.stop.cancelled() => return,
            }
        }
        let mut merged = BTreeMap::new();
        let ids = {
            let mut feed = events.browser.lock().unwrap();
            if feed.clients.is_empty() || app.stop.is_cancelled() {
                feed.running = false;
                return;
            }
            for client in feed.clients.values() {
                for &(kind, ref query) in &client.kinds {
                    let all = merged.entry(kind).or_insert_with(|| Selection {
                        after: query.after,
                        accounts: BTreeSet::new(),
                    });
                    all.after = all.after.min(query.after);
                    all.accounts.extend(&query.accounts);
                }
            }
            feed.clients.keys().copied().collect::<Vec<_>>()
        };
        let pages = match app
            .operation(browser_notification_batch, json!(merged))
            .await
        {
            Ok(data) => data,
            Err(error) => {
                crate::runtime::trace::diagnostic(
                    322,
                    format_args!("浏览器通知读取失败: {}", error.1),
                );
                let mut feed = events.browser.lock().unwrap();
                feed.clients.clear();
                feed.running = false;
                return;
            }
        };
        {
            // 查询期间新增的客户端可能订阅了其他账户，不能用此次结果推进其水位。
            let mut feed = events.browser.lock().unwrap();
            for id in ids {
                if feed
                    .clients
                    .get_mut(&id)
                    .is_some_and(|c| !c.deliver(&pages))
                {
                    feed.clients.remove(&id);
                }
            }
            if feed.clients.is_empty() {
                feed.running = false;
                return;
            }
        }
        more = pages
            .as_object()
            .unwrap()
            .values()
            .any(|p| p["events"].as_array().unwrap().len() == 128);
    }
}
