//! 一个组合是最小提交单位，子单、逐笔归属、执行意图和审计随组一起提交。
//! 已结束的组只按编号读取，保留幂等键，不能在重启后重用。
use crate::{error::AnalysisError, storage_connection::open_reader, writer_scope};
use rusqlite::params;
use std::path::Path;

fn sql(e: rusqlite::Error) -> AnalysisError {
    AnalysisError::caused_by("CONDITIONAL_STORAGE", e)
}

pub const SCHEMA: &str = "
CREATE TABLE conditional_group (
 account_id INTEGER NOT NULL REFERENCES account(id) ON DELETE CASCADE,
 group_id TEXT NOT NULL, revision INTEGER NOT NULL, active INTEGER NOT NULL,
 symbol TEXT NOT NULL, execution_id TEXT NOT NULL, taken INTEGER NOT NULL, takeover TEXT NOT NULL,
 document TEXT NOT NULL, PRIMARY KEY(account_id,group_id)
);
CREATE INDEX ix_conditional_active ON conditional_group(account_id,active);
CREATE INDEX ix_conditional_taken ON conditional_group(account_id,symbol,execution_id) WHERE taken=1;";

pub fn load(path: &str, account: i64, id: Option<&str>) -> Result<Vec<String>, AnalysisError> {
    let conn = open_reader(Path::new(path))?;
    let mut query = conn
        .prepare(if id.is_some() {
            "SELECT document FROM conditional_group WHERE account_id=?1 AND group_id=?2"
        } else {
            "SELECT document FROM conditional_group WHERE account_id=?1 AND active=1 AND ?2 IS NULL"
        })
        .map_err(sql)?;
    let rows = query
        .query_map(params![account, id], |r| r.get(0))
        .map_err(sql)?;
    rows.collect::<Result<_, _>>().map_err(sql)
}

pub struct Record<'a> {
    pub id: &'a str,
    pub revision: i64,
    pub active: bool,
    pub symbol: &'a str,
    pub execution: &'a str,
    pub taken: bool,
    pub takeover: &'a str,
    pub document: String,
}

pub fn commit(path: &str, account: i64, rows: &[Record<'_>]) -> Result<(), AnalysisError> {
    let c = writer_scope::open_writer(Path::new(path))?;
    writer_scope::immediate(&c, || {
        for row in rows {
            let sql_text = if row.revision == 1 {
                "INSERT OR IGNORE INTO conditional_group(
                    account_id,group_id,revision,active,symbol,execution_id,taken,document,takeover
                 ) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)"
            } else {
                "UPDATE conditional_group SET revision=?3,active=?4,taken=?7,document=?8,takeover=?9
                 WHERE account_id=?1 AND group_id=?2 AND revision=?3-1
                   AND symbol=?5 AND execution_id=?6 AND active=1"
            };
            let count = c
                .execute(
                    sql_text,
                    params![
                        account,
                        row.id,
                        row.revision,
                        row.active,
                        row.symbol,
                        row.execution,
                        row.taken,
                        row.document,
                        row.takeover
                    ],
                )
                .map_err(sql)?;
            if count != 1 {
                return Err(AnalysisError::new(
                    "CONFLICT",
                    "条件单编号已存在或状态已变更",
                ));
            }
        }
        Ok(())
    })
}

pub fn taken_symbols(path: &str, account: i64) -> Result<Vec<String>, AnalysisError> {
    let c = open_reader(Path::new(path))?;
    let mut query = c
        .prepare("SELECT DISTINCT symbol FROM conditional_group WHERE account_id=?1 AND taken=1")
        .map_err(sql)?;
    let rows = query.query_map([account], |r| r.get(0)).map_err(sql)?;
    rows.collect::<Result<_, _>>().map_err(sql)
}

// 同一补发链的后续步骤也不能恢复已经被接管的合约。
pub fn taken(path: &str, account: i64, symbol: &str, run: &str) -> Result<bool, AnalysisError> {
    let c = open_reader(Path::new(path))?;
    c.query_row(
        "SELECT EXISTS (SELECT 1 FROM conditional_group c WHERE c.account_id=?1 AND c.symbol=?2
      AND c.taken=1 AND (c.execution_id=?3 OR c.takeover=?3 OR c.takeover IN
      (SELECT a.execution_id FROM supplement_step a JOIN supplement_step b ON a.group_id=b.group_id
       WHERE b.execution_id=?3) OR c.execution_id IN
      (SELECT a.execution_id FROM supplement_step a JOIN supplement_step b ON a.group_id=b.group_id
       WHERE b.execution_id=?3)))",
        params![account, symbol, run],
        |r| r.get(0),
    )
    .map_err(sql)
}
