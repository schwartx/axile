//! Persisted dashboard inputs, read on the caller's single SQLite snapshot.

use std::collections::HashMap;

use rusqlite::Connection;
use serde_json::{json, Map, Value};

use crate::assets;

fn database(error: rusqlite::Error) -> String {
    format!("DASHBOARD_READ: {error}")
}

fn invalid(message: &str) -> String {
    format!("INVALID_DATA: {message}")
}

fn observations(
    connection: &Connection,
    cte: &str,
    ids: &str,
) -> Result<HashMap<i64, Value>, String> {
    let mut statement = connection
        .prepare(&format!(
            "{cte}
        SELECT p.* FROM business_asset_position p
        WHERE p.asset_id IN (SELECT asset_fact_id FROM observations)
        ORDER BY p.asset_id,p.ordinal"
        ))
        .map_err(database)?;
    let mut rows = statement.query([ids]).map_err(database)?;
    let mut positions: HashMap<String, Vec<(i64, Value)>> = HashMap::new();
    while let Some(row) = rows.next().map_err(database)? {
        positions
            .entry(row.get("asset_id").map_err(database)?)
            .or_default()
            .push((
                row.get("ordinal").map_err(database)?,
                assets::position(row)?,
            ));
    }
    let mut statement = connection
        .prepare(&format!(
            "{cte}
        SELECT a.*,s.account_id,s.created_at_us,s.source AS snapshot_source,
        {} AS owner_valid FROM observations s
        JOIN business_asset_snapshot a ON a.asset_id=s.asset_fact_id",
            assets::OWNER_VALID
        ))
        .map_err(database)?;
    let mut rows = statement.query([ids]).map_err(database)?;
    let mut result = HashMap::new();
    while let Some(row) = rows.next().map_err(database)? {
        if !row.get::<_, bool>("owner_valid").map_err(database)? {
            return Err(invalid(
                "asset observation belongs to another snapshot, account or execution",
            ));
        }
        let source: String = row.get("snapshot_source").map_err(database)?;
        if !matches!(source.as_str(), "manual" | "execution") {
            return Err(invalid("invalid snapshot source"));
        }
        let asset_id: String = row.get("asset_id").map_err(database)?;
        let assets = assets::observation(
            row,
            positions.get(&asset_id).map(Vec::as_slice).unwrap_or(&[]),
        )?;
        result.insert(row.get("account_id").map_err(database)?, json!({
            "assets": assets, "created_at": crate::time_us::read(row, "created_at_us").map_err(database)?
        }));
    }
    Ok(result)
}

pub fn dashboard_inputs(connection: &Connection, account_ids: &[i64]) -> Result<Value, String> {
    if account_ids.is_empty() {
        return Ok(json!({}));
    }
    let ids = json!(account_ids).to_string();
    let cte = "WITH ids AS (SELECT DISTINCT value AS id FROM json_each(?1)),
        observations AS (SELECT s.* FROM ids JOIN account_asset_snapshot s ON s.id=(
            SELECT s.id FROM account_asset_snapshot s
            WHERE s.account_id=ids.id AND EXISTS (SELECT 1 FROM business_asset_snapshot a
                WHERE a.asset_id=s.asset_fact_id AND a.observation_valid IS TRUE)
            ORDER BY s.id DESC LIMIT 1))";
    let mut observations = observations(connection, cte, &ids)?;
    let performance =
        crate::analysis::summaries(connection, account_ids).map_err(|e| e.to_string())?;
    let mut statement = connection
        .prepare(&format!(
            "{cte},
        recent AS (SELECT r.* FROM ids JOIN executerecord r ON r.id=(
            SELECT id FROM executerecord WHERE account_id=ids.id AND result_staged=0 ORDER BY id DESC LIMIT 1))
        SELECT ids.id,r.id,r.created_at_us,r.is_success,r.display_status
        FROM ids
        LEFT JOIN recent r ON r.account_id=ids.id"
        ))
        .map_err(database)?;
    let mut rows = statement.query([&ids]).map_err(database)?;
    let mut result = Map::new();
    while let Some(row) = rows.next().map_err(database)? {
        let id: i64 = row.get(0).map_err(database)?;
        let latest = if row.get::<_, Option<i64>>(1).map_err(database)?.is_some() {
            let status: Option<String> = row.get(4).map_err(database)?;
            json!({"created_at":crate::time_us::read(row, 2).map_err(database)?,
                "is_success":row.get::<_, i64>(3).map_err(database)?,
                "display_status":status.filter(|s| !s.trim().is_empty()).map(|s| s.trim().to_owned())})
        } else {
            Value::Null
        };
        let observation = observations.remove(&id).unwrap_or(Value::Null);
        let summary = performance
            .get(id.to_string())
            .cloned()
            .unwrap_or(Value::Null);
        let pnl = crate::cash_flows::live_pnl(connection, id, &observation, &summary)
            .map_err(|e| e.to_string())?;
        result.insert(
            id.to_string(),
            json!({
                "latest":latest, "observation":observation,
                "live_daily_return":pnl.as_ref().map(|p| p.rate()), "live_daily_pnl":pnl,
                "performance":performance.get(id.to_string()).cloned().unwrap_or_else(|| json!({
                    "version":null,"status":"empty","computed_at":null,"observed_at":null,
                    "account_equity":null,"account_daily_return":null,"points":[]
                }))
            }),
        );
    }
    Ok(Value::Object(result))
}
