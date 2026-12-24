//! 唯一的变更消费者只唤醒相应的任务。持久化队列决定实际待办。
use super::{analysis, notifications, timecheck, trace, transfer, App, Error, Result};
use serde_json::json;
use std::time::Duration;
use tokio::{
    sync::{mpsc, Notify},
    task::JoinHandle,
};

pub(super) struct Jobs {
    pub analysis: Notify,
    pub in_flight: tokio_util::task::TaskTracker,
    notifications: mpsc::UnboundedSender<i64>,
}

impl Jobs {
    pub fn new() -> (Self, mpsc::UnboundedReceiver<i64>) {
        let (tx, rx) = mpsc::unbounded_channel();
        (
            Self {
                analysis: Notify::new(),
                notifications: tx,
                in_flight: Default::default(),
            },
            rx,
        )
    }

    pub fn notify(&self, id: i64) {
        let _ = self.notifications.send(id);
    }
}

async fn consume(app: App) {
    let manager = app.supervisor.as_ref().unwrap();
    loop {
        let events = manager.events.read().await;
        let mut closed = false;
        for (id, source, detail) in events {
            match source.as_str() {
                "closed" => closed = true,
                "trace" => trace::collect(&app, Some(id)).await,
                "error" => crate::runtime::trace::diagnostic(
                    319,
                    format_args!("账户主管异常 account_id={id} {detail}"),
                ),
                "quota_disconnected" => crate::runtime::trace::diagnostic(
                    320,
                    format_args!("额度通知流中断 account_id={id}"),
                ),
                event => {
                    app.events.changed(event);
                    if matches!(event, "account_analysis" | "ready") {
                        app.jobs.analysis.notify_one();
                    }
                    if matches!(event, "notification_event" | "ready") {
                        app.jobs.notify(id);
                    }
                }
            }
        }
        if closed {
            return;
        }
    }
}

async fn recover(app: &App) -> Result<()> {
    let path = app.database()?;
    let request = json!({"created_at":super::super::observation().1});
    loop {
        let file = path.clone();
        let data = request.clone();
        match tokio::task::spawn_blocking(move || {
            axile_storage::server::recover_on_startup(&file, &data)
        })
        .await?
        {
            Err(error) if error.code == "EXECUTION_WRITE_BUSY" => tokio::select! {
                _=tokio::time::sleep(Duration::from_secs(1)) => {},
                _=app.stop.cancelled() => return Err(Error::new(503,"启动已取消")),
            },
            result => return result.map(|_| ()).map_err(Error::from),
        }
    }
}

pub(super) async fn start(
    app: &App,
    rx: mpsc::UnboundedReceiver<i64>,
) -> Result<Vec<JoinHandle<()>>> {
    let mut tasks = Vec::new();
    let Some(manager) = app.supervisor.as_ref().filter(|m| !m.options.diagnostic) else {
        return Ok(tasks);
    };
    // No worker may replay a notification left in calling, or resume a trading request after a restart.
    let result: Result<()> = async {
        let supervisor = manager.clone();
        tokio::task::spawn_blocking(move || -> Result<()> {
            let path = &supervisor.options.database;
            axile_storage::connection_recover(path, &serde_json::Value::Null)?;
            axile_storage::control_monitor_recover(
                path,
                &json!({"now_ms":super::super::now_us()/1000}),
            )?;
            supervisor.listen().map_err(Error::internal)
        })
        .await??;
        recover(app).await?;
        tasks.push(notifications::start(app, rx).await?);
        tasks.push(timecheck::start(app).await?);
        tasks.push(analysis::start(app).await?);
        tasks.push(transfer::start(app).await?);
        let owner = manager.clone();
        tasks.push(tokio::spawn(trace::watch(app.clone())));
        tasks.push(tokio::spawn(consume(app.clone())));
        tasks.push(tokio::spawn(async move {
            if let Err(error) = owner.clone().restore().await {
                owner.events.failed(0, error);
            }
        }));
        Ok(())
    }
    .await;
    if let Err(error) = result {
        app.stop.cancel();
        for task in tasks {
            let _ = task.await;
        }
        return Err(error);
    }
    Ok(tasks)
}

pub(super) async fn shutdown(app: &App, tasks: Vec<JoinHandle<()>>) -> Result<()> {
    app.stop.cancel();
    app.validations.close().await;
    // 已脱离 HTTP 连接的操作仍需要账户与数据库。
    app.jobs.in_flight.close();
    app.jobs.in_flight.wait().await;
    // Retiring a child emits one final trace event; consume through "closed" before closing SQLite.
    let mut result = Ok(());
    if let Some(manager) = &app.supervisor {
        result = manager.clone().shutdown().await.map_err(Error::from);
    }
    for task in tasks {
        if let Err(e) = task.await {
            result = Err(e.into());
        }
    }
    result
}
