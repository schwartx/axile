//! 从已发布的 0033 直接迁至最终结构；所有转换由外层事务原子提交。

use crate::error::AnalysisError;
use crate::json_codec::{self as json, number_value};
use rusqlite::{params_from_iter, types::Value as SqlValue, Connection, Params};
use serde_json::{Map, Value};

mod account_identity;
mod business;
mod guards;
pub(super) use guards::analysis_triggers;
mod schema;
mod times;
mod trades;

pub(super) use business::{broker_fields, convert_result_ticks};

type Object = Map<String, Value>;
type Result<T> = std::result::Result<T, AnalysisError>;

pub(super) fn create(connection: &Connection) -> Result<()> {
    execute(connection, include_str!("schema_0034.sql"))?;
    execute(connection, include_str!("structured/business.sql"))?;
    execute(
        connection,
        &include_str!("../analysis/schema.sql").replace("broker_type", "trade_channel"),
    )?;
    times::upgrade(connection)?;
    guards::install_business(connection)?;
    guards::install_analysis(connection)?;
    guards::install_incremental(connection)
}

pub(super) fn upgrade(connection: &Connection) -> Result<()> {
    // 0033 predates these names; reject collisions before replacing managed SQL.
    if let Some(object) = rows(
        connection,
        "SELECT type,name FROM sqlite_schema WHERE (type='trigger' AND lower(name) GLOB 'business_facts_0034_*') OR (type='index' AND lower(name) IN ('ix_executerecord_account_time_id','ix_schedule_skip_account_time_id','ix_target_weight_snapshot_account_portfolio_id',
          'ix_notification_dispatch','ix_event_recovery','ix_symbol_confirmation')) ORDER BY name LIMIT 1",
        [],
    )?.first() {
        return Err(error(format!(
            "Cannot upgrade 0033: reserved {} name {}; rename it before migrating",
            text(object, "type")?, text(object, "name")?
        )));
    }
    check_analysis_dependencies(connection, super::BASELINE_REVISION)?;
    guards::drop_analysis(connection)?;
    let state = rows(
        connection,
        "SELECT account_id,source_version FROM account_analysis",
        [],
    )?;
    for table in [
        "performance_cost_trade",
        "performance_cost_execution",
        "performance_snapshot",
        "account_analysis",
    ] {
        execute(connection, &format!("DROP TABLE {table}"))?;
    }
    execute(connection, include_str!("structured/analysis.sql"))?;
    execute(
        connection,
        &include_str!("../analysis/schema.sql").replace("broker_type", "trade_channel"),
    )?;
    requeue_analysis(connection, state, "retry_at_us")?;
    business::upgrade(connection)?;
    account_identity::upgrade(connection)?;
    super::execution_views::upgrade(connection)?;
    times::upgrade(connection)?;
    schema::install_query_indexes(connection)?;
    guards::install_analysis(connection)?;
    guards::install_incremental(connection)
}

pub(super) fn downgrade(connection: &Connection) -> Result<()> {
    preflight_downgrade(connection)?;
    execute(
        connection,
        "DROP INDEX IF EXISTS ix_target_weight_snapshot_account_portfolio_id;
         DROP INDEX IF EXISTS ix_notification_dispatch;
         DROP INDEX IF EXISTS ix_event_recovery;
         DROP INDEX IF EXISTS ix_symbol_confirmation;",
    )?;
    guards::drop_analysis(connection)?;
    let state = rows(
        connection,
        "SELECT account_id,source_version FROM account_analysis",
        [],
    )?;
    schema::drop_query_indexes(connection)?;
    times::downgrade(connection)?;
    business::downgrade(connection)?;
    account_identity::downgrade(connection)?;
    for table in crate::analysis::TABLES
        .iter()
        .chain(["analysis_calendar_day", "account_analysis"].iter())
    {
        execute(connection, &format!("DROP TABLE {}", quote(table)))?;
    }
    execute(connection, include_str!("structured/analysis_0033.sql"))?;
    requeue_analysis(connection, state, "retry_at")
}

pub(super) fn install_query_indexes(connection: &Connection) -> Result<()> {
    execute(connection, "CREATE INDEX IF NOT EXISTS ix_target_weight_snapshot_account_portfolio_id
            ON target_weight_snapshot(account_id,portfolio_id,id) WHERE normalized_weights_kind NOT IN ('null','missing');
        CREATE INDEX IF NOT EXISTS ix_notification_dispatch
            ON notification_event(status,account_id,sequence,event_type) WHERE status='pending' OR status='calling';
        CREATE INDEX IF NOT EXISTS ix_event_recovery ON execution_event(account_id,event_type);
        CREATE INDEX IF NOT EXISTS ix_symbol_confirmation ON execution_symbol_result(
            record_id,node_kind,map_key,json_extract(audit_evidence,'$.unrecognized_fields.expected_volume'),
            json_extract(audit_evidence,'$.unrecognized_fields.position_confirmed'))
            WHERE node_kind='object' AND json_type(audit_evidence,'$.unrecognized_fields.expected_volume') IN ('integer','real')")
}

fn requeue_analysis(connection: &Connection, state: Vec<Object>, retry: &str) -> Result<()> {
    for row in state {
        insert(connection, "account_analysis", &row)?;
    }
    execute(connection,&format!("UPDATE account_analysis SET source_version=source_version+1,requested=1,running_version=NULL,failures=0,{retry}=0,error=NULL"))
}

pub(super) fn preflight_downgrade(connection: &Connection) -> Result<()> {
    check_analysis_dependencies(connection, super::PUBLIC_HEAD_NUMBER)?;
    business::preflight_downgrade(connection)
}

pub(super) fn check_analysis_dependencies(
    connection: &Connection,
    source_revision: u32,
) -> Result<()> {
    let known_columns: &[&str] = if source_revision == super::BASELINE_REVISION {
        &[
            "account_id",
            "source_version",
            "published_version",
            "current_snapshot",
            "previous_snapshot",
            "requested",
            "running_version",
            "failures",
            "retry_at",
            "error",
            "logic_version",
            "engine_version",
        ]
    } else {
        &[
            "account_id",
            "source_version",
            "requested",
            "running_version",
            "failures",
            "retry_at_us",
            "error",
            "running_token",
            "dirty_record",
        ]
    };
    for column in rows(connection, "PRAGMA table_xinfo(account_analysis)", [])? {
        let name = text(&column, "name")?;
        if !known_columns.contains(&name)
            && !(source_revision >= super::ANALYSIS_SAMPLE_REVISION && name == "running_dirty")
        {
            return Err(error(format!(
                "Cannot rebuild account_analysis: custom column {name}; preserve or remove it before migrating"
            )));
        }
    }
    let dependencies = rows(connection,
        "SELECT name FROM sqlite_schema WHERE tbl_name='account_analysis' AND type IN ('index','trigger') AND sql IS NOT NULL ORDER BY name", [])?;
    if let Some(dependency) = dependencies.first() {
        return Err(error(format!(
            "Cannot rebuild account_analysis: custom dependency {}; preserve or remove it before migrating",
            text(dependency, "name")?
        )));
    }
    Ok(())
}

fn error(message: impl Into<String>) -> AnalysisError {
    AnalysisError::new("MIGRATION_ERROR", message)
}

fn sql(error: rusqlite::Error) -> AnalysisError {
    AnalysisError::new("MIGRATION_SQL", error.to_string())
}

fn quote(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn execute(connection: &Connection, statement: &str) -> Result<()> {
    connection.execute_batch(statement).map_err(sql)
}

fn rows(connection: &Connection, statement: &str, parameters: impl Params) -> Result<Vec<Object>> {
    let mut query = connection.prepare(statement).map_err(sql)?;
    let names: Vec<String> = query
        .column_names()
        .iter()
        .map(|name| (*name).to_owned())
        .collect();
    let mapped = query
        .query_map(parameters, |row| {
            let mut result = Object::new();
            for (index, name) in names.iter().enumerate() {
                let value = match row.get::<_, SqlValue>(index)? {
                    SqlValue::Null => Value::Null,
                    SqlValue::Integer(value) => Value::from(value),
                    SqlValue::Real(value) => number_value(value),
                    SqlValue::Text(value) => Value::String(value),
                    SqlValue::Blob(value) => blob_value(value),
                };
                result.insert(name.clone(), value);
            }
            Ok(result)
        })
        .map_err(sql)?;
    mapped.collect::<std::result::Result<_, _>>().map_err(sql)
}

fn one(connection: &Connection, statement: &str, parameters: impl Params) -> Result<Object> {
    let mut result = rows(connection, statement, parameters)?;
    if result.len() != 1 {
        return Err(error("Expected exactly one historical row"));
    }
    Ok(result.remove(0))
}

fn value<'a>(row: &'a Object, name: &str) -> &'a Value {
    row.get(name).unwrap_or(&Value::Null)
}

fn text<'a>(row: &'a Object, name: &str) -> Result<&'a str> {
    value(row, name)
        .as_str()
        .ok_or_else(|| error(format!("Missing historical text: {name}")))
}

fn integer(row: &Object, name: &str) -> Result<i64> {
    value(row, name)
        .as_i64()
        .ok_or_else(|| error(format!("Missing historical integer: {name}")))
}

fn json_value(value: &Value) -> Result<Value> {
    match value {
        Value::String(source) => json::parse(source).map_err(error),
        Value::Object(source)
            if source.len() == 1 && source.contains_key("$historical_sqlite_blob") =>
        {
            use base64::Engine;
            let encoded = value
                .get("$historical_sqlite_blob")
                .and_then(Value::as_str)
                .ok_or_else(|| error("Invalid historical SQLite BLOB"))?;
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(encoded)
                .map_err(|_| error("Invalid historical SQLite BLOB"))?;
            json::parse_bytes(&bytes).map_err(error)
        }
        other => Ok(other.clone()),
    }
}

fn blob_value(value: Vec<u8>) -> Value {
    use base64::Engine;
    serde_json::json!({"$historical_sqlite_blob":base64::engine::general_purpose::STANDARD.encode(value)})
}

fn db_value(value: &Value) -> Result<SqlValue> {
    Ok(match value {
        Value::Null => SqlValue::Null,
        Value::Bool(value) => SqlValue::Integer(i64::from(*value)),
        Value::Number(value) => match value.as_i64() {
            Some(value) => SqlValue::Integer(value),
            None => SqlValue::Real(
                value
                    .as_f64()
                    .or_else(|| value.to_string().parse::<f64>().ok())
                    .ok_or_else(|| error("Invalid historical number"))?,
            ),
        },
        Value::String(value) => SqlValue::Text(value.clone()),
        other => SqlValue::Text(serde_json::to_string(other).map_err(|e| error(e.to_string()))?),
    })
}

fn insert(connection: &Connection, table: &str, row: &Object) -> Result<()> {
    let columns = row
        .keys()
        .map(|key| quote(key))
        .collect::<Vec<_>>()
        .join(",");
    let marks = vec!["?"; row.len()].join(",");
    let parameters = row.values().map(db_value).collect::<Result<Vec<_>>>()?;
    connection
        .execute(
            &format!("INSERT INTO {} ({columns}) VALUES ({marks})", quote(table)),
            params_from_iter(parameters),
        )
        .map_err(sql)?;
    Ok(())
}

fn update(
    connection: &Connection,
    table: &str,
    row: &Object,
    predicate: &str,
    keys: &[Value],
) -> Result<()> {
    let assignments = row
        .keys()
        .map(|key| format!("{}=?", quote(key)))
        .collect::<Vec<_>>()
        .join(",");
    let mut parameters = row.values().map(db_value).collect::<Result<Vec<_>>>()?;
    parameters.extend(keys.iter().map(db_value).collect::<Result<Vec<_>>>()?);
    connection
        .execute(
            &format!(
                "UPDATE {} SET {assignments} WHERE {predicate}",
                quote(table)
            ),
            params_from_iter(parameters),
        )
        .map_err(sql)?;
    Ok(())
}

fn page(connection: &Connection, table: &str, after: i64) -> Result<Vec<Object>> {
    rows(
        connection,
        &format!(
            "SELECT * FROM {} WHERE id>? ORDER BY id LIMIT 100",
            quote(table)
        ),
        [after],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upgrade_reconciles_legacy_summary_depth_and_rejects_independent_values() {
        use serde_json::json;

        let db = Connection::open_in_memory().unwrap();
        db.execute_batch("PRAGMA foreign_keys=OFF").unwrap();
        crate::calendar::register_time_function(&db).unwrap();
        crate::migrations::load_0033(&db);
        db.execute_batch(
            r#"INSERT INTO account(id,name,market,trade_channel,brokerage,created_at,updated_at)
             VALUES(1,'saved','FUTURES','ctp','','2026-10-28','2026-10-28');
             INSERT INTO executerecord(id,account_id,execution_id,is_success,created_at,raw_input,raw_result)
             VALUES(7,1,'e',1,'2026-10-28','{}','{"symbol_results":{"A":{"first_tick":{
                "bid_price":100,"bid_volume":3,"bid_price_2":0,"bid_volume_2":0}}}}');
             INSERT INTO execution_artifact(execution_id,artifact_type,schema_version,content,created_at,id)
             SELECT execution_id,'EXECUTION_SUMMARY',1,raw_result,created_at,1 FROM executerecord;"#
        ).unwrap();
        let tx = db.unchecked_transaction().unwrap();
        tx.execute_batch(
            "UPDATE execution_artifact SET content=json_set(content,'$.symbol_results.A.first_tick.bid_volume_2',9)"
        ).unwrap();
        let message = upgrade(&tx).unwrap_err().error;
        assert!(message.contains("independent summary field symbol_results"));
        tx.rollback().unwrap();

        upgrade(&db).unwrap();
        let result = crate::business_detail::read_result(&db, 1, 7).unwrap();
        let bids = &result["symbol_results"]["A"]["first_tick"]["bids"];
        assert_eq!(bids, &json!([[100.0, 3.0]]));
    }
}
