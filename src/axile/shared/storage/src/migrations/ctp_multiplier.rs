//! Repair only lot multipliers evidenced by the same execution and contract.
use std::collections::BTreeMap;

use rusqlite::{params, Connection};
use serde_json::{json, Value};

use super::{invalid, sql, AnalysisError};
use crate::business_facts_ops::summary_refs::resolve_artifact_content;

fn snapshot_multipliers(
    connection: &Connection,
    execution: Option<&str>,
    account: i64,
) -> Result<BTreeMap<String, Option<f64>>, AnalysisError> {
    let mut result = BTreeMap::new();
    let mut stmt = connection.prepare("SELECT artifact_type,content FROM execution_artifact
        WHERE execution_id=?1 AND artifact_type COLLATE NOCASE IN ('account_snapshot_before','account_snapshot')").map_err(sql)?;
    let mut rows = stmt.query([execution]).map_err(sql)?;
    while let Some(row) = rows.next().map_err(sql)? {
        let kind: String = row.get(0).map_err(sql)?;
        let raw: String = row.get(1).map_err(sql)?;
        let content: Value = serde_json::from_str(&raw).map_err(|e| invalid(e.to_string()))?;
        let artifact = json!({"execution_id":execution,"artifact_type":kind,"content":content});
        let content = resolve_artifact_content(connection, &artifact, Some(account))?;
        if let Some(positions) = content
            .pointer("/account_assets/positions")
            .and_then(Value::as_array)
        {
            for position in positions {
                let Some(symbol) = position["symbol"].as_str() else {
                    continue;
                };
                let Some(n) = position
                    .pointer("/extra/volume_multiple")
                    .and_then(Value::as_f64)
                    .filter(|n| n.is_finite() && *n > 0.0)
                else {
                    continue;
                };
                result
                    .entry(symbol.to_owned())
                    .and_modify(|previous| {
                        if *previous != Some(n) {
                            *previous = None;
                        }
                    })
                    .or_insert(Some(n));
            }
        }
    }
    Ok(result)
}

pub(super) fn backfill(connection: &Connection) -> Result<Value, AnalysisError> {
    let mut query = connection
        .prepare(
            "SELECT z.record_id,z.path,s.map_key,r.execution_id,r.account_id,z.reference_price,z.unit_notional
        FROM execution_symbol_sizing z JOIN execution_symbol_result s
            ON s.record_id=z.record_id AND z.path=s.path || '/sizing'
        JOIN executerecord r ON r.id=z.record_id
        LEFT JOIN execution_input i ON i.id=r.input_id
        WHERE z.unit_multiplier IS NULL AND z.sizing_mode IN ('quantity','lots')
          AND lower(coalesce(nullif(r.channel_type,''),i.channel_type))='ctp'
        ORDER BY z.record_id,z.path",
        )
        .map_err(sql)?;
    let candidates = query
        .query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, Option<f64>>(5)?,
                r.get::<_, Option<f64>>(6)?,
            ))
        })
        .map_err(sql)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(sql)?;
    let (mut filled, mut missing, mut conflicts) = (0, 0, 0);
    let mut previous = None;
    let mut multipliers = BTreeMap::new();
    let mut accounts = std::collections::BTreeSet::new();
    for (record, path, symbol, execution, account, price, notional) in candidates {
        if previous != Some(record) {
            multipliers = snapshot_multipliers(connection, execution.as_deref(), account)?;
            previous = Some(record);
        }
        // CTP stores unit_notional as reference_price times an integer lot multiplier.
        let derived = price.zip(notional).and_then(|(price, value)| {
            let n = (value / price).round();
            (price.is_finite() && price > 0.0 && n.is_finite() && n > 0.0 && price * n == value)
                .then_some(n)
        });
        let evidence = match (multipliers.get(&symbol).copied(), derived) {
            (Some(Some(snapshot)), Some(n)) if snapshot != n => Some(None),
            (Some(snapshot), _) => Some(snapshot),
            (None, n) => n.map(Some),
        };
        match evidence {
            Some(Some(n)) => {
                connection.execute("UPDATE execution_symbol_sizing SET unit_multiplier=?3 WHERE record_id=?1 AND path=?2", params![record,path,n]).map_err(sql)?;
                accounts.insert(account);
                filled += 1;
            }
            Some(None) => conflicts += 1,
            None => missing += 1,
        }
    }
    for account in accounts {
        connection.execute("INSERT INTO account_analysis(account_id,source_version,dirty_record,requested) VALUES(?1,1,0,1)
            ON CONFLICT(account_id) DO UPDATE SET source_version=source_version+1,dirty_record=0,requested=1,failures=0,retry_at_us=0,error=NULL",[account]).map_err(sql)?;
    }
    Ok(json!({"filled":filled,"missing":missing,"conflicts":conflicts}))
}
