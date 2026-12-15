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

fn targets(connection: &Connection, cte: &str, ids: &str) -> Result<HashMap<i64, Value>, String> {
    let mut statement = connection
        .prepare(&format!(
            "{cte}
        SELECT t.account_id,t.normalized_weights_kind,t.weights_metadata,w.map_key,w.value,t.target_mode
        FROM targets t LEFT JOIN target_weight_snapshot_weight w
        ON w.snapshot_id=t.id AND w.role='normalized_weights'
        ORDER BY t.account_id,w.map_key"
        ))
        .map_err(database)?;
    let mut rows = statement.query([ids]).map_err(database)?;
    let mut result = HashMap::new();
    while let Some(row) = rows.next().map_err(database)? {
        let id: i64 = row.get(0).map_err(database)?;
        let kind: String = row.get(1).map_err(database)?;
        match kind.as_str() {
            "mapping" => {
                let weights = result.entry(id).or_insert_with(|| json!({"mode":row.get::<_,String>(5).unwrap_or_else(|_| "weight".into()),"targets":{}}));
                if let Some(key) = row.get::<_, Option<String>>(3).map_err(database)? {
                    weights["targets"][key] =
                        json!(row.get::<_, Option<f64>>(4).map_err(database)?);
                }
            }
            "invalid" => {
                let metadata: String = row.get(2).map_err(database)?;
                let metadata: Value =
                    serde_json::from_str(&metadata).map_err(|e| invalid(&e.to_string()))?;
                let value = metadata
                    .pointer("/normalized_weights/columns/value")
                    .ok_or_else(|| invalid("missing invalid target evidence"))?;
                result.insert(
                    id,
                    json!({"mode":row.get::<_,String>(5).map_err(database)?,"targets":value}),
                );
            }
            _ => return Err(invalid("unknown target weight snapshot container state")),
        }
    }
    if result.values().any(|target| target["mode"] == "quantity") {
        let mut sizing = connection
            .prepare(&format!(
                "{cte}
            SELECT t.account_id,s.map_key,z.target_quantity FROM targets t
            JOIN executerecord r ON r.execution_id=t.execution_id AND r.account_id=t.account_id
            JOIN execution_symbol_result s ON s.record_id=r.id
            JOIN execution_symbol_sizing z ON z.record_id=s.record_id AND z.path=s.path || '/sizing'
            WHERE t.target_mode='quantity' AND z.sizing_mode='quantity'"
            ))
            .map_err(database)?;
        let mut rows = sizing.query([ids]).map_err(database)?;
        while let Some(row) = rows.next().map_err(database)? {
            let id: i64 = row.get(0).map_err(database)?;
            let symbol: String = row.get(1).map_err(database)?;
            let target = result.get_mut(&id).expect("selected target");
            if !target["sizing"].is_object() {
                target["sizing"] = json!({});
            }
            target["sizing"][symbol] = json!(row.get::<_, Option<f64>>(2).map_err(database)?);
        }
    }
    Ok(result)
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
        bindings AS (SELECT b.* FROM ids JOIN portfolioaccount b ON b.id=(
            SELECT id FROM portfolioaccount WHERE account_id=ids.id ORDER BY id DESC LIMIT 1)),
        observations AS (SELECT s.* FROM ids JOIN account_asset_snapshot s ON s.id=(
            SELECT s.id FROM account_asset_snapshot s
            WHERE s.account_id=ids.id AND EXISTS (SELECT 1 FROM business_asset_snapshot a
                WHERE a.asset_id=s.asset_fact_id AND a.observation_valid IS TRUE)
            ORDER BY s.id DESC LIMIT 1)),
        targets AS (SELECT t.* FROM bindings b JOIN target_weight_snapshot t ON t.id=(
            SELECT id FROM target_weight_snapshot WHERE account_id=b.account_id
                AND portfolio_id=b.portfolio_id AND normalized_weights_kind NOT IN ('null','missing')
            ORDER BY id DESC LIMIT 1))";
    let mut observations = observations(connection, cte, &ids)?;
    let mut targets = targets(connection, cte, &ids)?;
    let performance =
        crate::analysis::summaries(connection, account_ids).map_err(|e| e.to_string())?;
    let mut statement = connection
        .prepare(&format!(
            "{cte},
        recent AS (SELECT r.* FROM ids JOIN executerecord r ON r.id=(
            SELECT id FROM executerecord WHERE account_id=ids.id AND result_staged=0 ORDER BY id DESC LIMIT 1))
        SELECT ids.id,b.portfolio_id,r.id,r.created_at_us,r.is_success,r.display_status
        FROM ids LEFT JOIN bindings b ON b.account_id=ids.id
        LEFT JOIN recent r ON r.account_id=ids.id"
        ))
        .map_err(database)?;
    let mut rows = statement.query([&ids]).map_err(database)?;
    let mut result = Map::new();
    while let Some(row) = rows.next().map_err(database)? {
        let id: i64 = row.get(0).map_err(database)?;
        let latest = if row.get::<_, Option<i64>>(2).map_err(database)?.is_some() {
            let status: Option<String> = row.get(5).map_err(database)?;
            json!({"created_at":crate::time_us::read(row, 3).map_err(database)?,
                "is_success":row.get::<_, i64>(4).map_err(database)?,
                "display_status":status.filter(|s| !s.trim().is_empty()).map(|s| s.trim().to_owned())})
        } else {
            Value::Null
        };
        let target = targets.remove(&id);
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
                "portfolio_id":row.get::<_, Option<i64>>(1).map_err(database)?,
                "latest":latest, "observation":observation,
                "live_daily_return":pnl.as_ref().map(|p| p.rate()), "live_daily_pnl":pnl,
                "target_weights":target.as_ref().map(|target| if target["mode"] == "weight" {target["targets"].clone()} else {Value::Null}),
                "sizing_quantities":target.as_ref().and_then(|target| target.get("sizing")).cloned(),
                "target_mode":target.as_ref().map(|target| target["mode"].clone()).unwrap_or(json!("weight")),
                "target_quantities":target.as_ref().filter(|target| target["mode"] == "quantity").map(|target| target["targets"].clone()),
                "performance":performance.get(id.to_string()).cloned().unwrap_or_else(|| json!({
                    "version":null,"status":"empty","computed_at":null,"observed_at":null,
                    "account_equity":null,"account_daily_return":null,"points":[]
                }))
            }),
        );
    }
    Ok(Value::Object(result))
}
