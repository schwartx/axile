use crate::common::{failure, ReplayResult};
use rusqlite::{types::Value, Connection, OpenFlags};
use serde_json::Value as Json;
fn error(error: impl std::fmt::Display) -> crate::ReplayError {
    failure("INDEX", error.to_string())
}

pub(super) fn lookup_rows(
    connection: &Connection,
    operation: &str,
    input: Vec<Json>,
) -> ReplayResult<(Vec<String>, Vec<Vec<Value>>)> {
    if input.len() > 144 {
        return Err(failure("BUDGET", "replay lookup parameters"));
    }
    let values = input
        .into_iter()
        .map(|v| match v {
            Json::String(v) => Ok(Value::Text(v)),
            Json::Number(v) => v
                .as_i64()
                .map(Value::Integer)
                .ok_or_else(|| failure("INPUT", "replay lookup integer")),
            _ => Err(failure("INPUT", "replay lookup scalar")),
        })
        .collect::<ReplayResult<Vec<_>>>()?;
    let sql = crate::queries::query(operation, values.len()).map_err(|v| failure("INPUT", v))?;
    let mut statement = connection.prepare_cached(&sql).map_err(error)?;
    let columns = statement
        .column_names()
        .iter()
        .map(|v| v.to_string())
        .collect::<Vec<_>>();
    let mut cursor = statement
        .query(rusqlite::params_from_iter(values))
        .map_err(error)?;
    let mut rows = Vec::new();
    let mut bytes = 0;
    while let Some(row) = cursor.next().map_err(error)? {
        if rows.len() == 256 {
            return Err(failure("BUDGET", "replay lookup rows"));
        }
        let mut result = Vec::new();
        for index in 0..columns.len() {
            let value: Value = row.get(index).map_err(error)?;
            bytes += match &value {
                Value::Text(v) => v.len(),
                Value::Blob(v) => v.len(),
                _ => 8,
            };
            if bytes > 1024 * 1024 {
                return Err(failure("BUDGET", "replay lookup bytes"));
            }
            result.push(value);
        }
        rows.push(result);
    }
    Ok((columns, rows))
}

/// One read transaction. Returning true from cancel interrupts SQLite.
pub struct ReplayIndex(Connection);
impl ReplayIndex {
    pub fn open(
        root: &std::path::Path,
        account: u64,
        cancel: impl FnMut() -> bool + Send + std::panic::RefUnwindSafe + 'static,
    ) -> ReplayResult<Self> {
        let dir = crate::common::account_directory(root, account, false)?;
        let path = crate::common::child_file(&dir, ".replay-v2.sqlite")?;
        Self::open_path(&path, cancel)
    }
    pub fn open_path(
        path: &std::path::Path,
        cancel: impl FnMut() -> bool + Send + std::panic::RefUnwindSafe + 'static,
    ) -> ReplayResult<Self> {
        if std::fs::symlink_metadata(path)
            .map_err(crate::io_error)?
            .file_type()
            .is_symlink()
        {
            return Err(failure("PATH", "replay index is a symlink"));
        }
        let db =
            Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(error)?;
        db.set_prepared_statement_cache_capacity(64);
        db.busy_timeout(std::time::Duration::from_millis(100))
            .map_err(error)?;
        db.execute_batch("PRAGMA query_only=ON; PRAGMA cache_size=-2048; PRAGMA mmap_size=0; PRAGMA temp_store=FILE;").map_err(error)?;
        db.progress_handler(100, Some(cancel));
        db.execute_batch("BEGIN").map_err(error)?;
        Ok(Self(db))
    }
    pub fn lookup(
        &self,
        operation: &str,
        parameters: &str,
    ) -> ReplayResult<(Vec<String>, Vec<Vec<Value>>)> {
        if parameters.len() > 600 * 1024 {
            return Err(failure("BUDGET", "replay lookup parameters"));
        }
        lookup_rows(
            &self.0,
            operation,
            serde_json::from_str(parameters).map_err(error)?,
        )
    }
    pub fn locations(&self, request: &Json) -> ReplayResult<serde_json::Map<String, Json>> {
        crate::pages::locations(&self.0, request)
    }
}
