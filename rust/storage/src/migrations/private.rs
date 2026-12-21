//! 私有码表只作为数据传入；修补、摘要物化和字段恢复共用调用方事务。

use std::collections::BTreeSet;

use rusqlite::{params, Connection, Params, Row};
use serde_json::{json, Map, Value};

use crate::business_detail;
use crate::business_facts_ops::{result_extensions, result_symbols};
use crate::error::AnalysisError;

use super::error_patch::{self, Change};
use crate::json_codec::parse as parse_legacy_json;

type Result<T> = std::result::Result<T, AnalysisError>;
type Object = Map<String, Value>;

fn sql(error: rusqlite::Error) -> AnalysisError {
    AnalysisError::new("MIGRATION_SQL", error.to_string())
}

fn invalid(message: impl Into<String>) -> AnalysisError {
    AnalysisError::new("MIGRATION_ERROR", message)
}

fn conflict(table: &str, id: &str) -> AnalysisError {
    AnalysisError::new(
        "MIGRATION_CONFLICT",
        format!("migration restore conflict: {table}:{id}"),
    )
}

fn identifier(name: &str) -> Result<String> {
    if name.is_empty()
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        || name.as_bytes()[0].is_ascii_digit()
    {
        return Err(invalid("invalid migration backup identifier"));
    }
    Ok(format!("\"{name}\""))
}

fn typed(connection: &Connection) -> Result<bool> {
    let mut statement = connection
        .prepare("PRAGMA table_info(executerecord)")
        .map_err(sql)?;
    let columns = statement
        .query_map([], |row| row.get::<_, String>(1))
        .map_err(sql)?;
    for column in columns {
        if column.map_err(sql)? == "raw_result" {
            return Ok(false);
        }
    }
    Ok(true)
}

fn rows(
    connection: &Connection,
    sql_text: &str,
    values: impl Params,
    table: &str,
) -> Result<Vec<Object>> {
    let mut statement = connection.prepare(sql_text).map_err(sql)?;
    let mut cursor = statement.query(values).map_err(sql)?;
    let mut result = Vec::new();
    while let Some(row) = cursor.next().map_err(sql)? {
        result.push(business_detail::decode(row, table).map_err(AnalysisError::from)?);
    }
    Ok(result)
}

fn id(row: &Object) -> Result<i64> {
    row.get("id")
        .and_then(Value::as_i64)
        .ok_or_else(|| invalid("invalid migration row id"))
}

fn text<'a>(row: &'a Object, key: &str) -> Option<&'a str> {
    row.get(key).and_then(Value::as_str)
}

fn detail(connection: &Connection, record: &Object) -> Result<Value> {
    let account_id = record
        .get("account_id")
        .and_then(Value::as_i64)
        .ok_or_else(|| invalid("invalid migration account id"))?;
    let detail =
        business_detail::read(connection, account_id, id(record)?).map_err(AnalysisError::from)?;
    Ok(detail)
}

fn content(artifact: &Object) -> Value {
    match artifact.get("content") {
        Some(Value::String(value)) => parse_legacy_json(value).unwrap_or(Value::Null),
        Some(value) => value.clone(),
        None => Value::Null,
    }
}

fn evidence(connection: &Connection, execution_id: Option<&str>) -> Result<Vec<Value>> {
    let Some(execution_id) = execution_id else {
        return Ok(Vec::new());
    };
    let records = rows(
        connection,
        "SELECT * FROM executerecord WHERE execution_id=?1 ORDER BY id",
        [execution_id],
        "executerecord",
    )?;
    let mut evidence = Vec::new();
    for record in records {
        let projected = detail(connection, &record)?;
        evidence.push(projected["input"].clone());
        evidence.push(projected["result"].clone());
    }
    for artifact in rows(connection,
        "SELECT * FROM execution_artifact WHERE execution_id=?1 AND artifact_type IN ('STANDARD_INPUT','EXECUTION_SUMMARY') ORDER BY id",
        [execution_id], "execution_artifact")?
    {
        evidence.push(content(&artifact));
    }
    let column = super::brokers::column(connection, "execution_event", "channel").map_err(sql)?;
    let mut statement = connection
        .prepare(&format!(
            "SELECT DISTINCT {column} FROM execution_event WHERE execution_id=?1"
        ))
        .map_err(sql)?;
    let brokers = statement
        .query_map([execution_id], |row| row.get::<_, Option<String>>(0))
        .map_err(sql)?;
    for broker in brokers {
        evidence.push(json!({"broker_type": broker.map_err(sql)?}));
    }
    Ok(evidence)
}

fn write_artifact(connection: &Connection, artifact: &Object, document: &Value) -> Result<()> {
    connection
        .execute(
            "UPDATE execution_artifact SET content=?1 WHERE id=?2",
            params![document.to_string(), id(artifact)?],
        )
        .map_err(sql)?;
    error_patch::invalidate(connection, text(artifact, "execution_id"))
}

fn write_result(
    connection: &Connection,
    record: &Object,
    document: &Value,
    changes: &[Change],
) -> Result<()> {
    let record_id = id(record)?;
    let head = crate::migrations::legacy_result::execution_head_values(
        document,
        record.get("is_success").and_then(Value::as_i64),
    )?;
    connection.execute(
        "UPDATE executerecord SET error=?1,display_error=?2,technical_detail=?3,audit_evidence=?4 WHERE id=?5",
        params![text(&head,"error"), text(&head,"display_error"), text(&head,"technical_detail"), head["audit_evidence"].to_string(), record_id],
    ).map_err(sql)?;
    let document = document
        .as_object()
        .ok_or_else(|| invalid("invalid migration result document"))?;
    let extension =
        result_extensions::encode_extensions(record_id, document).map_err(AnalysisError::from)?;
    let changed = connection
        .execute(
            "UPDATE execution_extension SET audit_evidence=?1 WHERE record_id=?2",
            params![extension["audit_evidence"].to_string(), record_id],
        )
        .map_err(sql)?;
    if changed != 1 {
        return Err(invalid(format!(
            "migration result extension missing: executerecord:{record_id}"
        )));
    }
    let changed_symbols: BTreeSet<&str> = changes
        .iter()
        .filter_map(|change| {
            (change.path.len() > 2 && change.path[0] == "symbol_results")
                .then(|| change.path[1].as_str())
                .flatten()
        })
        .collect();
    if changed_symbols.is_empty() {
        return Ok(());
    }
    let (_, symbols, _, _, _, _) =
        result_symbols::encode_symbols(record_id, &Value::Object(document.clone()))?;
    {
        for symbol in &symbols {
            if !text(symbol, "map_key").is_some_and(|key| changed_symbols.contains(key)) {
                continue;
            }
            let changed = connection.execute(
                "UPDATE execution_symbol_result SET error=?1,technical_detail=?2,audit_evidence=?3 WHERE record_id=?4 AND path=?5",
                params![text(symbol,"error"), text(symbol,"technical_detail"), symbol["audit_evidence"].to_string(), record_id, text(symbol,"path")],
            ).map_err(sql)?;
            if changed != 1 {
                return Err(invalid(format!(
                    "migration symbol result missing: executerecord:{record_id}:{}",
                    symbol["path"]
                )));
            }
        }
    }
    Ok(())
}

/// 复用冻结规则；类型化库只写错误字段、对应扩展及摘要正文。
pub(super) fn patch_errors(
    connection: &Connection,
    backup_name: &str,
    codes: &Value,
    dry_run: bool,
) -> Result<Value> {
    if !typed(connection)? {
        return error_patch::patch_errors(connection, backup_name, codes, dry_run);
    }
    let mut fields = 0usize;
    let mut scan = Map::new();
    for table in ["executerecord", "execution_artifact"] {
        let mut last_id = -1;
        loop {
            let predicate = if table == "execution_artifact" {
                " AND artifact_type='EXECUTION_SUMMARY'"
            } else {
                ""
            };
            let batch = rows(
                connection,
                &format!("SELECT * FROM {table} WHERE id>?1{predicate} ORDER BY id LIMIT 500"),
                [last_id],
                table,
            )?;
            if batch.is_empty() {
                break;
            }
            for row in &batch {
                let (own_input, original) = if table == "executerecord" {
                    let projected = detail(connection, row)?;
                    (projected["input"].clone(), projected["result"].clone())
                } else {
                    (Value::Null, content(row))
                };
                let mut channels = vec![own_input];
                channels.extend(evidence(connection, text(row, "execution_id"))?);
                let (patched, changes) = error_patch::patch_document(&original, &channels, codes)?;
                for key in [
                    Some("scanned_rows"),
                    changes.is_empty().then_some(if original.is_object() {
                        "unchanged_rows"
                    } else {
                        "invalid_shape_rows"
                    }),
                ]
                .into_iter()
                .flatten()
                {
                    let count = scan.get(key).and_then(Value::as_u64).unwrap_or_default();
                    scan.insert(key.into(), json!(count + 1));
                }
                fields += changes.len();
                if dry_run || changes.is_empty() {
                    continue;
                }
                if table == "executerecord" {
                    write_result(connection, row, &patched, &changes)?;
                } else {
                    write_artifact(connection, row, &patched)?;
                }
            }
            last_id = id(batch.last().expect("nonempty batch"))?;
        }
    }
    Ok(json!({"fields":fields,"scan":scan}))
}

struct Backup {
    table: String,
    row_id: String,
    column: String,
    identity: Value,
    change: Change,
}

impl Backup {
    fn read(row: &Row<'_>) -> Result<Self> {
        fn json_value(row: &Row<'_>, index: usize) -> Result<Value> {
            let text: Option<String> = row.get(index).map_err(sql)?;
            match text {
                None => Ok(Value::Null),
                Some(text) => parse_legacy_json(&text).map_err(invalid),
            }
        }
        let path = json_value(row, 3)?
            .as_array()
            .cloned()
            .ok_or_else(|| invalid("invalid migration backup path"))?;
        Ok(Self {
            table: row.get(0).map_err(sql)?,
            row_id: row.get(1).map_err(sql)?,
            column: row.get(2).map_err(sql)?,
            identity: json_value(row, 10)?,
            change: Change {
                path,
                before_present: row.get(4).map_err(sql)?,
                before: json_value(row, 5)?,
                after_present: row.get(6).map_err(sql)?,
                after: json_value(row, 7)?,
                rule: row.get(8).map_err(sql)?,
            },
        })
    }
    fn key(&self) -> (&str, &str, &str) {
        (&self.table, &self.row_id, &self.column)
    }
}

fn restore_group(connection: &Connection, group: &[Backup], dry_run: bool) -> Result<()> {
    let first = &group[0];
    if !matches!(
        (first.table.as_str(), first.column.as_str()),
        ("executerecord", "raw_result") | ("execution_artifact", "content")
    ) {
        return Err(invalid(format!(
            "unsupported migration backup target: {}:{}",
            first.table, first.column
        )));
    }
    let row_id = first
        .row_id
        .parse::<i64>()
        .map_err(|_| conflict(&first.table, &first.row_id))?;
    let loaded = business_detail::load(connection, &first.table, "id", &json!(row_id))
        .map_err(AnalysisError::from)?;
    let row = loaded
        .first()
        .ok_or_else(|| conflict(&first.table, &first.row_id))?;
    let identity = first
        .identity
        .as_object()
        .ok_or_else(|| conflict(&first.table, &first.row_id))?;
    if identity
        .iter()
        .any(|(key, value)| row.get(key) != Some(value))
    {
        return Err(conflict(&first.table, &first.row_id));
    }
    let mut document = if first.table == "executerecord" {
        detail(connection, row)?["result"].clone()
    } else {
        content(row)
    };
    if !document.is_object() {
        return Err(conflict(&first.table, &first.row_id));
    }
    for backup in group {
        if error_patch::path_get(&document, &backup.change.path)
            != (backup.change.after_present, backup.change.after.clone())
        {
            return Err(AnalysisError::new(
                "MIGRATION_CONFLICT",
                format!(
                    "migration restore conflict: {}:{}:{}",
                    first.table,
                    first.row_id,
                    json!(backup.change.path)
                ),
            ));
        }
    }
    if dry_run {
        return Ok(());
    }
    for backup in group.iter().rev() {
        error_patch::path_set(
            &mut document,
            &backup.change.path,
            backup.change.before_present,
            &backup.change.before,
        )?;
    }
    let changes: Vec<Change> = group.iter().map(|backup| backup.change.clone()).collect();
    if first.table == "executerecord" {
        write_result(connection, row, &document, &changes)
    } else {
        write_artifact(connection, row, &document)
    }
}

/// 恢复前核对原身份和全部修补后值，冲突时保留备份供重试。
pub(super) fn restore_errors(
    connection: &Connection,
    backup_name: &str,
    dry_run: bool,
) -> Result<()> {
    if !typed(connection)? {
        return error_patch::restore_errors(connection, backup_name, dry_run);
    }
    let exists: bool = connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
            [backup_name],
            |row| row.get(0),
        )
        .map_err(sql)?;
    if !exists {
        return Err(invalid(format!("migration backup missing: {backup_name}; rollback is unavailable after 0034 cleanup, restore the pre-upgrade database backup instead")));
    }
    let mut statement = connection.prepare(&format!("SELECT table_name,row_id,json_column,path,before_present,before_value,after_present,after_value,rule,id,identity FROM {} ORDER BY table_name,row_id,json_column,id", identifier(backup_name)?)).map_err(sql)?;
    let mut cursor = statement.query([]).map_err(sql)?;
    let mut group: Vec<Backup> = Vec::new();
    while let Some(row) = cursor.next().map_err(sql)? {
        let backup = Backup::read(row)?;
        if group
            .first()
            .is_some_and(|first| first.key() != backup.key())
        {
            restore_group(connection, &group, dry_run)?;
            group.clear();
        }
        group.push(backup);
    }
    if !group.is_empty() {
        restore_group(connection, &group, dry_run)?;
    }
    drop(cursor);
    drop(statement);
    if !dry_run {
        connection
            .execute_batch(&format!("DROP TABLE {}", identifier(backup_name)?))
            .map_err(sql)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typed_restore_rejects_changed_identity_before_reading_owned_facts() {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(
                "CREATE TABLE executerecord(
                id INTEGER PRIMARY KEY,execution_id TEXT,account_id INTEGER,created_at TEXT);
             INSERT INTO executerecord VALUES(1,'new-owner',1,'date');",
            )
            .unwrap();
        let saved = Backup {
            table: "executerecord".into(),
            row_id: "1".into(),
            column: "raw_result".into(),
            identity: json!({"execution_id":"original-owner","account_id":1,"created_at":"date"}),
            change: Change {
                path: vec![json!("error")],
                before_present: true,
                before: json!("code"),
                after_present: true,
                after: json!("readable"),
                rule: "LOCAL:example".into(),
            },
        };
        let error = restore_group(&connection, &[saved], true).unwrap_err();
        assert_eq!(error.code, "MIGRATION_CONFLICT");
        assert!(error.error.contains("executerecord:1"));
    }
}
