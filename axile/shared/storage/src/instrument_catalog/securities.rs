//! 可重建的证券静态资料。只在下载成功时创建，旧库可直接读取空目录。
use super::{sql, writer_scope, AnalysisError, Path};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Security {
    pub symbol: String,
    pub sec_name: String,
    pub sec_type1: u32,
    pub board: u32,
    pub price_tick: f64,
    pub trade_n: u8,
}

impl Security {
    fn read(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            symbol: row.get(0)?,
            sec_name: row.get(1)?,
            sec_type1: row.get(2)?,
            board: row.get(3)?,
            price_tick: row.get(4)?,
            trade_n: row.get(5)?,
        })
    }
    pub fn valid(&self) -> bool {
        self.symbol.split_once('.').is_some_and(|(code, exchange)| {
            matches!(exchange, "SH" | "SZ" | "BJ")
                && code.len() == 6
                && code.bytes().all(|b| b.is_ascii_digit())
        }) && !self.sec_name.trim().is_empty()
            && self.sec_name.len() <= 256
            && matches!(self.sec_type1, 1 | 2 | 8)
            && self.trade_n <= 2
            && self.price_tick.is_finite()
            && self.price_tick > 0.
    }
}

fn exists(c: &Connection) -> Result<bool, AnalysisError> {
    c.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='security_catalog')",
        [],
        |r| r.get(0),
    )
    .map_err(sql)
}

pub fn save(path: &str, rows: &[Security]) -> Result<usize, AnalysisError> {
    let mut seen = std::collections::HashSet::new();
    if rows.is_empty() || rows.iter().any(|r| !r.valid() || !seen.insert(&r.symbol)) {
        return Err(AnalysisError::new(
            "INVALID_INPUT",
            "证券资料为空、重复或不完整",
        ));
    }
    let c = writer_scope::open_writer(Path::new(path))?;
    writer_scope::immediate(&c, || {
        c.execute_batch(
            "CREATE TABLE IF NOT EXISTS security_catalog (
            symbol TEXT PRIMARY KEY NOT NULL, sec_name TEXT NOT NULL, sec_type1 INTEGER NOT NULL,
            board INTEGER NOT NULL, price_tick REAL NOT NULL CHECK(price_tick>0),
            trade_n INTEGER NOT NULL CHECK(trade_n BETWEEN 0 AND 2)) WITHOUT ROWID;",
        )
        .map_err(sql)?;
        let mut put=c.prepare("INSERT INTO security_catalog(symbol,sec_name,sec_type1,board,price_tick,trade_n)
            VALUES(?1,?2,?3,?4,?5,?6) ON CONFLICT(symbol) DO UPDATE SET sec_name=excluded.sec_name,
            sec_type1=excluded.sec_type1,board=excluded.board,price_tick=excluded.price_tick,trade_n=excluded.trade_n").map_err(sql)?;
        for row in rows {
            put.execute(params![
                row.symbol,
                row.sec_name,
                row.sec_type1,
                row.board,
                row.price_tick,
                row.trade_n
            ])
            .map_err(sql)?;
        }
        Ok(rows.len())
    })
}

pub fn delete(path: &str, symbol: &str) -> Result<bool, AnalysisError> {
    let c = writer_scope::open_writer(Path::new(path))?;
    Ok(exists(&c)?
        && c.execute("DELETE FROM security_catalog WHERE symbol=?1", [symbol])
            .map_err(sql)?
            != 0)
}

const FIELDS: &str =
    "SELECT symbol,sec_name,sec_type1,board,price_tick,trade_n FROM security_catalog";
pub fn lookup(path: &str, symbols: &[String]) -> Result<HashMap<String, Security>, AnalysisError> {
    crate::with_read_snapshot(Path::new(path), |c| {
        let mut result = HashMap::new();
        if exists(c)? {
            let mut query = c
                .prepare(&format!("{FIELDS} WHERE symbol=?1"))
                .map_err(sql)?;
            for symbol in symbols {
                if let Some(row) = query
                    .query_row([symbol], Security::read)
                    .optional()
                    .map_err(sql)?
                {
                    result.insert(symbol.clone(), row);
                }
            }
        }
        Ok(result)
    })
}

pub fn list(path: &str, search: &str, page: i64) -> Result<Value, AnalysisError> {
    const SIZE: i64 = 50;
    crate::with_read_snapshot(Path::new(path), |c| {
        let sources = c.prepare(
            "SELECT a.id FROM account a JOIN account_settings s ON s.account_id=a.id
             WHERE a.archived_at_us IS NULL AND (a.broker_type='gm' OR
              (a.broker_type='rebalance_signal' AND json_extract(s.connection,'$.quote_source.kind')='gm'))
             ORDER BY a.id",
        ).map_err(sql)?.query_map([], |r| r.get::<_,i64>(0)).map_err(sql)?
            .collect::<Result<Vec<_>, _>>().map_err(sql)?;
        if !exists(c)? {
            return Ok(json!({"rows":[],"page":1,"page_size":SIZE,"total":0,"sources":sources}));
        }
        let filter = "WHERE instr(symbol,upper(?1)) OR instr(lower(sec_name),lower(?1))";
        let total: i64 = c
            .query_row(
                &format!("SELECT count(*) FROM security_catalog {filter}"),
                [search],
                |r| r.get(0),
            )
            .map_err(sql)?;
        let page = page.clamp(1, ((total + SIZE - 1) / SIZE).max(1));
        let mut query = c
            .prepare(&format!(
                "{FIELDS} {filter} ORDER BY symbol LIMIT ?2 OFFSET ?3"
            ))
            .map_err(sql)?;
        let rows = query
            .query_map(params![search, SIZE, (page - 1) * SIZE], Security::read)
            .map_err(sql)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(sql)?;
        Ok(json!({"rows":rows,"page":page,"page_size":SIZE,"total":total,"sources":sources}))
    })
}
