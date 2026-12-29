//! Account journal over page-bounded scalar facts, in the caller's read transaction.

use std::collections::HashMap;

use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Map, Value};

use crate::cost_summary::Summary;

const PAGE: &str = "WITH page AS (
    SELECT json_extract(value,'$[0]') AS id,json_extract(value,'$[1]') AS occurred_at,
           json_extract(value,'$[2]') AS kind FROM json_each(?1)),
    selected AS (SELECT id FROM page WHERE kind=0)";
pub(crate) const OWNER_VALID: &str = "((a.record_id=r.id AND a.path=b.path AND a.scope=b.scope
    AND a.ordinal=b.ordinal AND a.map_key IS b.map_key) OR
    (a.input_id IN (r.input_id,r.result_input_id) AND i.account_id=r.account_id
    AND coalesce(i.owner_execution_id,i.execution_id) IS r.execution_id
    AND (i.execution_id IS NULL OR i.execution_id=r.execution_id)
    AND a.path='/after_account_assets' AND a.scope='after_pending' AND b.scope='after'))";

fn database(error: rusqlite::Error) -> String {
    format!("JOURNAL_READ_ERROR: {error}")
}

/// Direct optional bounds let SQLite seek the integer-time index.
pub(crate) fn time_predicate(column: &str, since: bool, until: bool) -> String {
    let mut predicate = String::new();
    if since {
        predicate.push_str(&format!(" AND {column}>=?2"));
    }
    if until {
        predicate.push_str(&format!(" AND {column}<?3"));
    }
    predicate
}

fn headers(since: bool, until: bool) -> String {
    format!(
        "SELECT id,created_at_us AS occurred_at,0 AS kind FROM executerecord
         WHERE account_id=?1 AND result_staged=0{}
         UNION ALL SELECT id,triggered_at_us,1 FROM schedule_skip
         WHERE account_id=?1{}",
        time_predicate("created_at_us", since, until),
        time_predicate("triggered_at_us", since, until)
    )
}

/// Return the final HTTP journal shape without reading execution or input payloads.
pub fn page(
    connection: &Connection,
    account_id: i64,
    skip: i64,
    limit: i64,
    since: Option<&str>,
    until: Option<&str>,
) -> Result<Value, String> {
    if skip < 0 || !(1..=500).contains(&limit) {
        return Err(
            "INVALID_REQUEST: skip must be nonnegative and limit must be 1 through 500".into(),
        );
    }
    let exists: bool = connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM account WHERE id=?1)",
            [account_id],
            |row| row.get(0),
        )
        .map_err(database)?;
    if !exists {
        return Err("ACCOUNT_NOT_FOUND: account does not exist".into());
    }
    let since = since
        .filter(|value| !value.is_empty())
        .map(crate::time_us::boundary)
        .transpose()?;
    let until = until
        .filter(|value| !value.is_empty())
        .map(crate::time_us::boundary)
        .transpose()?;
    let headers = headers(since.is_some(), until.is_some());
    let filter_args = params![account_id, since, until, limit, skip];
    let mut statement = connection
        .prepare(&format!("SELECT count(*) FROM ({headers})"))
        .map_err(database)?;
    let count: i64 = statement
        .query_row(&filter_args[..statement.parameter_count()], |row| {
            row.get(0)
        })
        .map_err(database)?;
    let selected_page = {
        let mut statement = connection
            .prepare(&format!(
                "SELECT id,occurred_at,kind FROM ({headers})
             ORDER BY occurred_at DESC,id DESC,kind LIMIT ?4 OFFSET ?5"
            ))
            .map_err(database)?;
        let rows = statement
            .query_map(filter_args, |row| {
                Ok(json!([
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?
                ]))
            })
            .map_err(database)?;
        Value::Array(
            rows.collect::<rusqlite::Result<Vec<_>>>()
                .map_err(database)?,
        )
        .to_string()
    };
    let args = [selected_page.as_str()];

    let mut symbols: HashMap<i64, Map<String, Value>> = HashMap::new();
    let mut statement = connection.prepare(&format!("{PAGE}
        SELECT s.record_id,s.map_key,s.node_kind,s.status,s.error,s.outcome,s.outcome_reason,s.reason_code
        FROM execution_symbol_result s JOIN selected p ON p.id=s.record_id
        ORDER BY s.record_id,s.map_key")).map_err(database)?;
    let mut rows = statement.query(args).map_err(database)?;
    while let Some(row) = rows.next().map_err(database)? {
        let fields = crate::executions::symbol_from_row(row)
            .map_err(|error| format!("JOURNAL_READ_ERROR: {error}"))?;
        symbols
            .entry(row.get(0).map_err(database)?)
            .or_default()
            .insert(row.get(1).map_err(database)?, Value::Object(fields));
    }

    let mut summaries = HashMap::new();
    let mut ticks = crate::fact_ticks::TickReader::new(connection).map_err(database)?;
    let mut trades = crate::fact_trades::TradeReader::new(connection).map_err(database)?;
    let mut statement = connection.prepare(&format!("{PAGE}
        SELECT r.id,r.created_at_us,r.facts_complete FROM executerecord r JOIN selected p ON p.id=r.id"))
        .map_err(database)?;
    let mut rows = statement.query(args).map_err(database)?;
    while let Some(row) = rows.next().map_err(database)? {
        let id: i64 = row.get(0).map_err(database)?;
        if !row.get::<_, bool>(2).map_err(database)? {
            return Err(format!("SOURCE_FACTS_INCOMPLETE: record {id}"));
        }
        let created: i64 = row.get(1).map_err(database)?;
        let prices = ticks.read(id).map_err(database)?;
        let fills = trades.read(id, created, &prices)?;
        let mut summary = Summary::empty();
        for fill in fills {
            summary.push(&fill);
        }
        summaries.insert(id, summary.output());
    }

    let mut totals = HashMap::new();
    let mut statement = connection
        .prepare(&format!(
            "{PAGE}
        SELECT b.record_id,a.total_asset,a.observation_valid,{OWNER_VALID} AS owner_valid
        FROM selected p JOIN business_asset_binding b ON b.record_id=p.id
        JOIN business_asset_snapshot a ON a.asset_id=b.asset_id
        JOIN executerecord r ON r.id=b.record_id LEFT JOIN execution_input i ON i.id=a.input_id
        WHERE b.path='/account_assets'"
        ))
        .map_err(database)?;
    let mut rows = statement.query(args).map_err(database)?;
    while let Some(row) = rows.next().map_err(database)? {
        if !row
            .get::<_, Option<bool>>(3)
            .map_err(database)?
            .unwrap_or(false)
        {
            return Err("JOURNAL_READ_ERROR: 资产观测属于其他执行或账户".into());
        }
        let total = if row.get::<_, bool>(2).map_err(database)? {
            json!(row.get::<_, Option<f64>>(1).map_err(database)?)
        } else {
            Value::Null
        };
        totals.insert(row.get::<_, i64>(0).map_err(database)?, total);
    }

    let mut data = Vec::new();
    let mut statement = connection
        .prepare(&format!(
            "{PAGE}
        SELECT r.id,r.execution_id,r.created_at_us,r.is_success,r.display_status,r.task_status,
        r.display_error,r.display_outcome,r.display_outcome_reason,r.reason_code,r.execution_kind,
        r.execution_time_us,
        EXISTS(SELECT 1 FROM execution_symbol_collection c WHERE c.record_id=r.id AND c.path='/symbol_results' AND c.node_kind='object'),
        (SELECT count(*) FROM account_trade t WHERE t.account_id=r.account_id AND t.execution_id=r.execution_id AND t.supplement IS NULL),
        p.kind,k.id,k.triggered_at_us,k.broker_type,k.calendar_id,k.calendar_day,k.calendar_label,k.reason_code
        FROM page p LEFT JOIN executerecord r ON p.kind=0 AND r.id=p.id
        LEFT JOIN schedule_skip k ON p.kind=1 AND k.id=p.id
        ORDER BY p.occurred_at DESC,p.id DESC,p.kind"
        ))
        .map_err(database)?;
    let mut rows = statement.query(args).map_err(database)?;
    while let Some(row) = rows.next().map_err(database)? {
        if row.get::<_, i64>(14).map_err(database)? == 1 {
            data.push(
                json!({"kind":"schedule_skip","id":row.get::<_, i64>(15).map_err(database)?,
                "occurred_at":crate::time_us::read(row,16).map_err(database)?,
                "broker_type":row.get::<_, String>(17).map_err(database)?,
                "calendar_id":row.get::<_, String>(18).map_err(database)?,
                "calendar_day":row.get::<_, String>(19).map_err(database)?,
                "calendar_label":row.get::<_, String>(20).map_err(database)?,
                "reason_code":row.get::<_, String>(21).map_err(database)?}),
            );
            continue;
        }
        let id: i64 = row.get(0).map_err(database)?;
        let created = crate::time_us::read(row, 2).map_err(database)?;
        let trade_count: i64 = row.get(13).map_err(database)?;
        let duration = row
            .get::<_, Option<i64>>(11)
            .map_err(database)?
            .filter(|value| *value >= 0)
            .map(|value| value as f64 / 1_000_000.0);
        let symbol_results = if row.get::<_, bool>(12).map_err(database)? {
            symbols.remove(&id).unwrap_or_default()
        } else {
            Map::new()
        };
        let mut record = json!({"id":id,"execution_id":row.get::<_, Option<String>>(1).map_err(database)?,
            "created_at":created,"is_success":row.get::<_, i64>(3).map_err(database)?,
            "symbol_results":symbol_results,"total_asset":totals.remove(&id).unwrap_or(Value::Null),
            "summary":summaries.remove(&id).unwrap_or_else(|| Summary::empty().output()),
            "duration_sec":duration,"trade_count":trade_count});
        for (index, name) in [
            "status",
            "task_status",
            "error",
            "outcome",
            "outcome_reason",
            "reason_code",
            "execution_kind",
        ]
        .iter()
        .enumerate()
        {
            let value = row
                .get::<_, Option<String>>(index + 4)
                .map_err(database)?
                .filter(|value| !value.is_empty());
            record[*name] = json!(value);
        }
        data.push(json!({"kind":"execution","occurred_at":created,"record":record}));
    }
    Ok(json!({"data":data,"count":count}))
}

/// Read one published execution in the same units and shape as the activity by symbol.
pub fn execution_trades(
    connection: &Connection,
    account_id: i64,
    execution: &str,
) -> Result<Value, String> {
    let (id, created, complete) = connection
        .query_row(
            "SELECT id,created_at_us,facts_complete FROM executerecord
             WHERE account_id=?1 AND execution_id=?2 AND result_staged=0",
            params![account_id, execution],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, bool>(2)?,
                ))
            },
        )
        .optional()
        .map_err(database)?
        .ok_or_else(|| "RECORD_NOT_FOUND: execution record does not exist".to_owned())?;
    if !complete {
        return Err(format!("SOURCE_FACTS_INCOMPLETE: record {id}"));
    }
    let prices = crate::fact_ticks::TickReader::new(connection)
        .map_err(database)?
        .read(id)
        .map_err(database)?;
    let fills = crate::fact_trades::TradeReader::new(connection)
        .map_err(database)?
        .read(id, created, &prices)?;
    Ok(Value::Array(
        fills
            .iter()
            .map(|trade| trade.cost_json(id, Some(execution)))
            .collect(),
    ))
}
