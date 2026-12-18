//! Bounded public execution headers and scalar analysis summaries.

use std::collections::HashMap;

use rusqlite::{params, Connection};
use serde_json::{json, Map, Value};

use crate::error::AnalysisError;

const FILTER: &str = "r.account_id=?1 AND (r.result_staged=0 OR ?2 IS NOT NULL OR ?3 IS NOT NULL) AND (?2 IS NULL OR r.execution_id=?2)
    AND (?3 IS NULL OR r.id=?3)";
pub(crate) const TRADE_JOINS: &str = "business_trade t JOIN business_trade_collection c
    ON c.record_id=t.record_id AND c.path=t.collection_path
    JOIN execution_symbol_result s ON s.record_id=c.record_id AND s.path=c.parent_path";
const INTEGER_FIELDS: &[&str] = &["id", "account_id", "is_success"];
const BOOLEAN_FIELDS: &[&str] = &[
    "success",
    "termination_cancel_attempted",
    "termination_forced",
    "termination_cancel_unconfirmed",
];
const TEXT_FIELDS: &[&str] = &[
    "execution_id",
    "input_id",
    "result_input_id",
    "status",
    "task_status",
    "error",
    "outcome",
    "outcome_reason",
    "reason_code",
    "msg",
    "execution_kind",
    "channel_type",
    "display_status",
    "display_error",
    "display_outcome",
    "display_outcome_reason",
    "termination_reason",
    "termination_mode",
    "termination_trigger",
];
const TIME_FIELDS: &[(&str, &str)] = &[
    ("created_at", "created_at_us"),
    ("termination_requested_at", "termination_requested_at_us"),
    ("termination_acked_at", "termination_acked_at_us"),
    ("termination_finished_at", "termination_finished_at_us"),
];
pub(crate) const SYMBOL_FIELDS: [&str; 5] = [
    "status",
    "error",
    "outcome",
    "outcome_reason",
    "reason_code",
];

fn database(error: rusqlite::Error) -> String {
    format!("EXECUTION_READ_ERROR: {error}")
}

pub(crate) fn validate_page(skip: i64, limit: i64) -> Result<(), String> {
    if skip < 0 || !(1..=500).contains(&limit) {
        return Err(
            "INVALID_REQUEST: skip must be nonnegative and limit must be 1 through 500".into(),
        );
    }
    Ok(())
}

pub(crate) fn account_exists(connection: &Connection, account_id: i64) -> rusqlite::Result<bool> {
    connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM account WHERE id=?1)",
        [account_id],
        |row| row.get(0),
    )
}

fn require_account(connection: &Connection, account_id: i64) -> Result<(), String> {
    if !account_exists(connection, account_id).map_err(database)? {
        return Err("ACCOUNT_NOT_FOUND: account does not exist".into());
    }
    Ok(())
}

pub(crate) fn read_symbol_fields(
    row: &rusqlite::Row<'_>,
    mut accept: impl FnMut(&str, String),
) -> Result<bool, AnalysisError> {
    let read_error =
        |error: rusqlite::Error| AnalysisError::new("EXECUTION_READ_ERROR", error.to_string());
    for name in SYMBOL_FIELDS {
        if let Some(value) = row.get::<_, Option<String>>(name).map_err(read_error)? {
            accept(name, value);
        }
    }
    Ok(row.get::<_, String>("node_kind").map_err(read_error)? == "object")
}

pub(crate) fn symbol_from_row(
    row: &rusqlite::Row<'_>,
) -> Result<Map<String, Value>, AnalysisError> {
    let mut fields = Map::new();
    if read_symbol_fields(row, |name, value| {
        fields.insert(name.into(), Value::String(value));
    })? {
        Ok(fields)
    } else {
        Ok(Map::from_iter([("outcome".into(), Value::Null)]))
    }
}

pub(crate) fn page_symbols(
    connection: &Connection,
    selected: &str,
    arguments: impl rusqlite::Params,
    prefix: &str,
) -> Result<HashMap<i64, Map<String, Value>>, String> {
    let database = |error: rusqlite::Error| format!("{prefix}: {error}");
    let mut symbol_statement = connection.prepare(&format!(
        "{selected}
         SELECT s.record_id,s.map_key AS symbol,s.node_kind,s.status,s.error,s.outcome,s.outcome_reason,s.reason_code
         FROM execution_symbol_result s JOIN selected p ON p.id=s.record_id
         ORDER BY s.record_id,s.map_key"
    )).map_err(database)?;
    let mut symbols: HashMap<i64, Map<String, Value>> = HashMap::new();
    let mut symbol_rows = symbol_statement.query(arguments).map_err(database)?;
    while let Some(row) = symbol_rows.next().map_err(database)? {
        let fields = symbol_from_row(row).map_err(|error| format!("{prefix}: {error}"))?;
        symbols
            .entry(row.get("record_id").map_err(database)?)
            .or_default()
            .insert(row.get("symbol").map_err(database)?, Value::Object(fields));
    }
    Ok(symbols)
}

fn records(
    connection: &Connection,
    page_ids: &str,
    arguments: impl rusqlite::Params + Copy,
) -> Result<Vec<Map<String, Value>>, String> {
    let mut symbols = page_symbols(
        connection,
        &format!("WITH selected AS ({page_ids})"),
        arguments,
        "EXECUTION_READ_ERROR",
    )?;
    let headers = TEXT_FIELDS
        .iter()
        .chain(INTEGER_FIELDS)
        .chain(BOOLEAN_FIELDS)
        .copied()
        .chain(std::iter::once("execution_time_us"))
        .chain(TIME_FIELDS.iter().map(|(_, column)| *column))
        .map(|name| format!("r.{name}"))
        .collect::<Vec<_>>()
        .join(",");
    let mut statement = connection
        .prepare(&format!(
            "WITH page AS ({page_ids}), counts AS (
             SELECT t.record_id, COUNT(*) AS trade_count,
                    COUNT(DISTINCT CASE WHEN t.trade_volume>0 THEN s.map_key END) AS symbol_count
             FROM page p CROSS JOIN {TRADE_JOINS}
             WHERE t.record_id=p.id AND c.state='array' GROUP BY t.record_id
         ) SELECT {headers},r.facts_complete,
         EXISTS(SELECT 1 FROM execution_symbol_collection c WHERE c.record_id=r.id AND c.path='/symbol_results' AND c.node_kind='object') AS has_symbol_results,
         COALESCE(counts.trade_count,0) AS trade_count, COALESCE(counts.symbol_count,0) AS symbol_count
         FROM page p JOIN executerecord r ON r.id=p.id
         LEFT JOIN counts ON counts.record_id=r.id ORDER BY r.id DESC"
        ))
        .map_err(database)?;
    let mut rows = statement.query(arguments).map_err(database)?;
    let mut data = Vec::new();
    while let Some(row) = rows.next().map_err(database)? {
        let id: i64 = row.get("id").map_err(database)?;
        let mut header = Map::new();
        for name in TEXT_FIELDS {
            header.insert(
                (*name).into(),
                json!(row.get::<_, Option<String>>(*name).map_err(database)?),
            );
        }
        for &(name, column) in TIME_FIELDS {
            let value = row
                .get::<_, Option<i64>>(column)
                .map_err(database)?
                .map(crate::time_us::format)
                .transpose()?;
            header.insert(name.into(), json!(value));
        }
        for &name in INTEGER_FIELDS {
            header.insert(
                name.into(),
                json!(row.get::<_, i64>(name).map_err(database)?),
            );
        }
        header.insert(
            "execution_time".into(),
            json!(row
                .get::<_, Option<i64>>("execution_time_us")
                .map_err(database)?
                .map(|value| value as f64 / 1_000_000.0)),
        );
        for &name in BOOLEAN_FIELDS {
            header.insert(
                name.into(),
                json!(row.get::<_, Option<bool>>(name).map_err(database)?),
            );
        }
        if !row.get::<_, bool>("facts_complete").map_err(database)? {
            return Err(format!(
                "SOURCE_FACTS_INCOMPLETE: record {id}: incomplete business facts"
            ));
        }
        let symbol_results = if row.get::<_, bool>("has_symbol_results").map_err(database)? {
            Value::Object(symbols.remove(&id).unwrap_or_default())
        } else {
            Value::Null
        };
        header.insert("symbol_results".into(), symbol_results);
        for name in ["trade_count", "symbol_count"] {
            header.insert(
                name.into(),
                json!(row.get::<_, i64>(name).map_err(database)?),
            );
        }
        data.push(header);
    }
    Ok(data)
}

/// Read within the caller's Store transaction; never load execution payloads.
pub fn page(
    connection: &Connection,
    account_id: i64,
    skip: i64,
    limit: i64,
    execution_id: Option<&str>,
    record_id: Option<i64>,
) -> Result<Value, String> {
    validate_page(skip, limit)?;
    require_account(connection, account_id)?;
    let arguments = params![account_id, execution_id, record_id, limit, skip];
    let count: i64 = connection
        .query_row(
            &format!("SELECT count(*) FROM executerecord r WHERE {FILTER}"),
            params![account_id, execution_id, record_id],
            |row| row.get(0),
        )
        .map_err(database)?;
    let page_ids = format!(
        "SELECT r.id FROM executerecord r WHERE {FILTER}
        ORDER BY r.id DESC LIMIT ?4 OFFSET ?5"
    );
    let data = records(connection, &page_ids, arguments)?;
    Ok(json!({"data":data,"count":count}))
}

/// Read one account-owned execution and its complete cold business evidence.
pub fn detail(connection: &Connection, account_id: i64, record_id: i64) -> Result<Value, String> {
    require_account(connection, account_id)?;
    let mut record = records(
        connection,
        "SELECT id FROM executerecord WHERE account_id=?1 AND id=?2",
        params![account_id, record_id],
    )?
    .pop()
    .ok_or_else(|| "RECORD_NOT_FOUND: execution record does not exist".to_owned())?;
    record.extend(crate::business_detail::read_map(
        connection, account_id, record_id,
    )?);
    Ok(Value::Object(record))
}
