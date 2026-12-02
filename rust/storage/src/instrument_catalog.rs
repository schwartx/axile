//! 可重建的期货合约规格缓存。

use std::path::Path;

use rusqlite::params;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::error::AnalysisError;
use crate::writer_scope;

#[derive(Deserialize, Serialize)]
struct Specs {
    exchange: String,
    symbol: String,
    kind: String,
    expiry: String,
    multiplier: f64,
    tick: f64,
    underlying_instr_id: Option<String>,
    product_id: Option<String>,
}

#[derive(Deserialize)]
struct Save {
    rows: Vec<Specs>,
    source: String,
    updated_at_us: i64,
}

fn sql(error: rusqlite::Error) -> AnalysisError {
    AnalysisError::caused_by("INSTRUMENT_CATALOG_SQL", error)
}

pub(crate) fn list(path: &str, request: &Value) -> Result<Value, AnalysisError> {
    let search = request["search"].as_str().unwrap_or_default();
    let products = request["products"].to_string();
    let page = request["page"].as_i64().unwrap_or(1).max(1);
    const PAGE_SIZE: i64 = 10;
    const MATCHED: &str = "WITH catalog AS (
        SELECT *, lower(coalesce(
            nullif(rtrim(substr(underlying_instr_id, instr(underlying_instr_id, '.')+1),'0123456789'),''),
            nullif(product_id,''), rtrim(symbol,'0123456789')
        )) AS product_code FROM instrument_catalog
    ), matched AS (
        SELECT * FROM catalog
        WHERE instr(lower(exchange||'.'||symbol),lower(?1))>0
           OR instr(product_code,lower(?1))>0
           OR instr(lower(coalesce(product_id,'')),lower(?1))>0
           OR product_code IN (SELECT value FROM json_each(?2))
    ), groups AS (SELECT DISTINCT exchange,product_code FROM matched)";
    crate::with_read_snapshot(Path::new(path), |connection| {
        let (total, group_total): (i64, i64) = connection
            .query_row(
                &format!("{MATCHED} SELECT (SELECT count(*) FROM matched), (SELECT count(*) FROM groups)"),
                params![search, products],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .map_err(sql)?;
        let page = page.min(((group_total + PAGE_SIZE - 1) / PAGE_SIZE).max(1));
        let mut statement = connection.prepare(&format!(
            "{MATCHED}, selected AS (
                SELECT * FROM groups ORDER BY product_code,exchange LIMIT ?3 OFFSET ?4
             )
             SELECT exchange,symbol,kind,expiry,multiplier,tick,product_id,source,updated_at_us,product_code
             FROM matched JOIN selected USING(exchange,product_code)
             ORDER BY product_code,exchange,expiry='',expiry,symbol"
        )).map_err(sql)?;
        let rows = statement.query_map(params![search, products, PAGE_SIZE, (page - 1) * PAGE_SIZE], |row| {
            Ok(json!({
                "exchange": row.get::<_, String>(0)?, "symbol": row.get::<_, String>(1)?,
                "kind": row.get::<_, String>(2)?, "expiry": row.get::<_, String>(3)?,
                "multiplier": row.get::<_, f64>(4)?, "tick": row.get::<_, f64>(5)?,
                "product_id": row.get::<_, Option<String>>(6)?, "source": row.get::<_, String>(7)?,
                "updated_at_us": row.get::<_, i64>(8)?,
                "product_code": row.get::<_, String>(9)?,
            }))
        }).map_err(sql)?.collect::<Result<Vec<_>, _>>().map_err(sql)?;
        Ok(
            json!({"rows": rows, "total": total, "group_total": group_total, "page": page, "page_size": PAGE_SIZE}),
        )
    })
}

pub(crate) fn delete(path: &str, request: &Value) -> Result<Value, AnalysisError> {
    let connection = writer_scope::open_writer(Path::new(path))?;
    let removed = connection
        .execute(
            "DELETE FROM instrument_catalog WHERE exchange=?1 AND symbol=?2",
            params![request["exchange"].as_str(), request["symbol"].as_str()],
        )
        .map_err(sql)?;
    Ok(json!(removed != 0))
}

pub(crate) fn load(path: &str, request: &Value) -> Result<Value, AnalysisError> {
    let today = request["today"]
        .as_str()
        .ok_or_else(|| AnalysisError::new("INSTRUMENT_CATALOG_VALUE", "缺少交易所日期"))?;
    crate::with_read_snapshot(Path::new(path), |connection| {
        let mut statement = connection
            .prepare(
                "SELECT exchange,symbol,kind,expiry,multiplier,tick,underlying_instr_id,product_id
                 FROM instrument_catalog WHERE expiry='' OR expiry>=?1",
            )
            .map_err(sql)?;
        let rows = statement
            .query_map([today], |row| {
                Ok(Specs {
                    exchange: row.get(0)?,
                    symbol: row.get(1)?,
                    kind: row.get(2)?,
                    expiry: row.get(3)?,
                    multiplier: row.get(4)?,
                    tick: row.get(5)?,
                    underlying_instr_id: row.get(6)?,
                    product_id: row.get(7)?,
                })
            })
            .map_err(sql)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(sql)?;
        Ok(json!(rows))
    })
}

pub(crate) fn save(path: &str, request: &Value) -> Result<Value, AnalysisError> {
    let request = Save::deserialize(request)
        .map_err(|error| AnalysisError::caused_by("INSTRUMENT_CATALOG_VALUE", error))?;
    let connection = writer_scope::open_writer(Path::new(path))?;
    writer_scope::immediate(&connection, || {
        let mut statement = connection
            .prepare_cached(
                "INSERT INTO instrument_catalog (
                    exchange,symbol,kind,expiry,multiplier,tick,underlying_instr_id,product_id,source,updated_at_us
                 ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)
                 ON CONFLICT(exchange,symbol) DO UPDATE SET
                    kind=excluded.kind,expiry=excluded.expiry,multiplier=excluded.multiplier,tick=excluded.tick,
                    underlying_instr_id=excluded.underlying_instr_id,product_id=excluded.product_id,
                    source=excluded.source,updated_at_us=excluded.updated_at_us
                 WHERE instrument_catalog.source<>'ctp' OR excluded.source='ctp'",
            )
            .map_err(sql)?;
        let mut existing = connection
            .prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM instrument_catalog WHERE exchange=?1 AND symbol=?2)",
            )
            .map_err(sql)?;
        let (mut added, mut updated, mut kept) = (0, 0, Vec::new());
        for row in request.rows {
            let found: bool = existing
                .query_row(params![row.exchange, row.symbol], |row| row.get(0))
                .map_err(sql)?;
            let changed = statement
                .execute(params![
                    row.exchange,
                    row.symbol,
                    row.kind,
                    row.expiry,
                    row.multiplier,
                    row.tick,
                    row.underlying_instr_id,
                    row.product_id,
                    request.source,
                    request.updated_at_us,
                ])
                .map_err(sql)?;
            if changed == 0 {
                kept.push(format!("{}.{}", row.exchange, row.symbol));
            } else if found {
                updated += 1;
            } else {
                added += 1;
            }
        }
        Ok(json!({"added": added, "updated": updated, "kept": kept}))
    })
}
