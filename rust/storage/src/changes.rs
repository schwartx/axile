//! 只收集变动的表与行号。连接归还时事务已结束，回调不在 SQLite 写锁内运行。
use pyo3::prelude::*;
use rusqlite::{hooks::Action, Connection};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

type Updates = BTreeSet<(i64, &'static str)>;
#[derive(Clone)]
struct Callback(Arc<dyn Fn(Updates) + Send + Sync>);

impl std::fmt::Debug for Callback {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DatabaseListener")
    }
}

type Listener = (PathBuf, Callback);
static LISTENER: Mutex<Option<Listener>> = Mutex::new(None);

#[pyfunction]
pub(crate) fn watch_database(path: &str, callback: Option<Py<PyAny>>) -> PyResult<()> {
    if let Some(callback) = callback {
        listen_database(path, move |changes| {
            Python::try_attach(|py| {
                if let Err(err) = callback.call1(py, (changes,)) {
                    err.write_unraisable(py, None);
                }
            });
        })?;
    } else {
        unlisten_database();
    }
    Ok(())
}

pub fn listen_database(path: &str, callback: impl Fn(Updates) + Send + Sync + 'static) -> std::io::Result<()> {
    *LISTENER.lock().unwrap() = Some((Path::new(path).canonicalize()?, Callback(Arc::new(callback))));
    Ok(())
}

pub fn unlisten_database() {
    *LISTENER.lock().unwrap() = None;
}

#[derive(Debug)]
pub(crate) struct Changes {
    callback: Callback,
    rows: Arc<Mutex<BTreeSet<(&'static str, i64)>>>,
}

impl Changes {
    pub fn attach(connection: &Connection, path: &Path) -> Option<Self> {
        let callback = {
            let listener = LISTENER.lock().unwrap();
            let (database, callback) = listener.as_ref()?;
            if path != database {
                return None;
            }
            callback.clone()
        };
        let rows = Arc::new(Mutex::new(BTreeSet::new()));
        let pending = rows.clone();
        connection.update_hook(Some(move |action, _: &str, table: &str, row| {
            let change = match table {
                "account_analysis" => ("account_analysis", row),
                "target_weight_snapshot" => ("target_weight_snapshot", row),
                "account_asset_snapshot" => ("account_asset_snapshot", row),
                "executerecord" => ("executerecord", row),
                "account_cash_flow" => ("account_cash_flow", row),
                "notification_event" if action == Action::SQLITE_INSERT => {
                    ("notification_event", row)
                }
                "execution_event" if action == Action::SQLITE_INSERT => ("execution_event", row),
                "account_trade" if action == Action::SQLITE_INSERT => ("feed", 0),
                "system_notification_state" => ("system_notification_state", 0),
                _ => return,
            };
            pending.lock().unwrap().insert(change);
        }));
        let pending = rows.clone();
        connection.rollback_hook(Some(move || pending.lock().unwrap().clear()));
        Some(Self { callback, rows })
    }

    pub fn publish(self, connection: &Connection) {
        connection.update_hook(None::<fn(Action, &str, &str, i64)>);
        connection.rollback_hook(None::<fn()>);
        let mut changes = BTreeSet::new();
        for &(table, row) in self.rows.lock().unwrap().iter() {
            let account: i64 = match table {
                "account_analysis" | "feed" | "system_notification_state" => row,
                _ => {
                    let sql = format!("SELECT account_id FROM {table} WHERE rowid=?1");
                    let Ok(Some(id)) =
                        connection.query_row(&sql, [row], |r| r.get::<_, Option<i64>>(0))
                    else {
                        continue;
                    };
                    id
                }
            };
            changes.insert((account, table));
        }
        if !changes.is_empty() {
            (self.callback.0)(changes);
        }
    }
}
