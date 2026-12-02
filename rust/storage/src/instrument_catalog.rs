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
                    source=excluded.source,updated_at_us=excluded.updated_at_us",
            )
            .map_err(sql)?;
        for row in request.rows {
            statement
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
        }
        Ok(Value::Null)
    })
}
