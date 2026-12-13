//! Shared writer-transaction scope for operation-level SQLite ownership.
//!
//! Operation entry points (analysis update, business facts ops) open one writer
//! connection and run their whole operation inside a single BEGIN IMMEDIATE,
//! so no partial state crosses the language boundary.

use std::path::Path;

use rusqlite::Connection;

use crate::error::AnalysisError;
use crate::storage_connection::ConnectionLease;

/// Open the single writer connection shared by all write-side operations.
pub(crate) fn open_writer(database: &Path) -> Result<ConnectionLease, AnalysisError> {
    crate::storage_connection::open_writer(database, true)
}

/// Run `work` inside one BEGIN IMMEDIATE transaction, committing on success
/// and rolling back on any error.
pub(crate) fn immediate<T>(
    connection: &Connection,
    work: impl FnOnce() -> Result<T, AnalysisError>,
) -> Result<T, AnalysisError> {
    connection
        .execute_batch("BEGIN IMMEDIATE;")
        .map_err(|error| AnalysisError::caused_by("PUBLICATION_WRITE", error))?;
    match work() {
        Ok(value) => {
            if let Err(error) = connection.execute_batch("COMMIT;") {
                let _ = connection.execute_batch("ROLLBACK;");
                return Err(AnalysisError::caused_by("PUBLICATION_WRITE", error));
            }
            Ok(value)
        }
        Err(error) => {
            let _ = connection.execute_batch("ROLLBACK;");
            Err(error)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_commit_rolls_back_and_releases_the_transaction() {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(
                "PRAGMA foreign_keys=ON;
                 CREATE TABLE parent(id INTEGER PRIMARY KEY);
                 CREATE TABLE child(parent_id INTEGER REFERENCES parent(id)
                     DEFERRABLE INITIALLY DEFERRED);",
            )
            .unwrap();
        let error = immediate(&connection, || {
            connection
                .execute("INSERT INTO child VALUES (1)", [])
                .unwrap();
            Ok(())
        })
        .unwrap_err();
        assert_eq!(error.code, "PUBLICATION_WRITE");
        assert!(connection.is_autocommit());
        assert_eq!(
            connection
                .query_row("SELECT COUNT(*) FROM child", [], |row| row.get::<_, i64>(0))
                .unwrap(),
            0
        );
    }
}
