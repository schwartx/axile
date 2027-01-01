//! 保护组提交规则、份额和核销证据。发送身份和委托回执由账户委托表记录。
//! 运行表仅供恢复。核清后同一事务移入只读审计，永久保留组编号。
use crate::{error::AnalysisError, storage_connection::open_reader, writer_scope};
use rusqlite::{params, Connection, OptionalExtension};
use std::{
    collections::{HashMap, HashSet},
    path::Path,
};

fn sql(e: rusqlite::Error) -> AnalysisError {
    AnalysisError::caused_by("CONDITIONAL_STORAGE", e)
}

pub const SCHEMA: &str = "
CREATE TABLE conditional_group (
 account_id INTEGER NOT NULL REFERENCES account(id) ON DELETE CASCADE,
 group_id TEXT NOT NULL, revision INTEGER NOT NULL, symbol TEXT NOT NULL,
 execution_id TEXT NOT NULL,
 document TEXT NOT NULL, PRIMARY KEY(account_id,group_id)
);
CREATE TABLE conditional_audit (
 account_id INTEGER NOT NULL REFERENCES account(id) ON DELETE CASCADE,
 group_id TEXT NOT NULL, revision INTEGER NOT NULL, symbol TEXT NOT NULL,
 execution_id TEXT NOT NULL,
 document TEXT NOT NULL CHECK(json_extract(document,'$.state') IS 'closed'),
 PRIMARY KEY(account_id,group_id)
);";

pub(crate) const ALLOCATIONS: &str = "
CREATE TABLE conditional_allocation (
 account_id INTEGER NOT NULL REFERENCES account(id) ON DELETE CASCADE,
 symbol TEXT NOT NULL, long INTEGER NOT NULL, revision INTEGER NOT NULL,
 floor REAL NOT NULL CHECK (floor >= 0),
 PRIMARY KEY(account_id,symbol,long)
);";

#[derive(Clone, Default, PartialEq, serde::Serialize)]
pub struct Allocation {
    #[serde(skip)]
    pub revision: i64,
    pub floor: f64,
}
pub type Allocations = HashMap<(String, bool), Allocation>;

// 归档只留交易证据，不保留连接指纹、底仓和在途状态。
fn archive_sql() -> String {
    let exits = crate::resident::exits_sql();
    format!("
INSERT INTO conditional_audit(account_id,group_id,revision,symbol,execution_id,document)
SELECT account_id,group_id,revision,symbol,execution_id,
       json_set(json_remove(document, '$.bound_key', '$.entry_done', '$.awaiting_fills',
                   '$.uncertain_cancel', '$.entry_key', '$.clear_pending','$.reserved','$.exit_seq'), '$.state','closed','$.source',execution_id,'$.exits',json(({exits})))
FROM conditional_group WHERE account_id=?1 AND group_id=?2")
}

pub(crate) fn require_inactive(c: &Connection, account: i64) -> Result<(), AnalysisError> {
    if c.query_row(
        "SELECT EXISTS(SELECT 1 FROM conditional_group WHERE account_id=?1)",
        [account],
        |r| r.get::<_, bool>(0),
    )
    .map_err(sql)?
    {
        return Err(AnalysisError::new(
            "ACCOUNT_CONFLICT",
            "存在未核清的条件单，请先处理保护组和关联委托",
        ));
    }
    Ok(())
}

pub fn load_active(
    path: &str,
    account: i64,
    recover: bool,
) -> Result<(Vec<(String, Option<String>, Option<i64>)>, Allocations), AnalysisError> {
    let db = open_reader(Path::new(path))?;
    let conn = db.unchecked_transaction().map_err(sql)?;
    // 历史传送的活动副本没有交易权限。遇到残留时拒绝启动，不能把未知风险当作空账本。
    if crate::transfer_ops::is_receiver(&conn)?
        && conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM conditional_group g JOIN transfer_rows r
         ON r.table_name='conditional_group' AND r.row_key=json_array(g.account_id,g.group_id)
         WHERE g.account_id=?1)",
                [account],
                |row| row.get::<_, bool>(0),
            )
            .map_err(sql)?
    {
        return Err(AnalysisError::new(
            "ACCOUNT_CONFLICT",
            "存在历史传送的条件单副本，禁止恢复交易",
        ));
    }
    let mut allocations = Allocations::new();
    let mut sides = conn
        .prepare(
            "SELECT symbol,long,revision,floor FROM conditional_allocation WHERE account_id=?1",
        )
        .map_err(sql)?;
    let mut rows = sides.query([account]).map_err(sql)?;
    while let Some(r) = rows.next().map_err(sql)? {
        allocations.insert(
            (r.get(0).map_err(sql)?, r.get(1).map_err(sql)?),
            Allocation {
                revision: r.get(2).map_err(sql)?,
                floor: r.get(3).map_err(sql)?,
            },
        );
    }
    let statement = if recover {
        "SELECT document, json_extract(document,'$.pending_decision'),
           (SELECT CASE WHEN state='blocked' THEN created_us/1000 END FROM resident_order
              WHERE account_id=?1 AND owner='exit:'||g.group_id ORDER BY rowid DESC LIMIT 1)
         FROM conditional_group g WHERE account_id=?1"
    } else {
        "SELECT document,NULL,NULL FROM conditional_group WHERE account_id=?1"
    };
    let mut query = conn.prepare(statement).map_err(sql)?;
    let groups = query
        .query_map([account], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .map_err(sql)?
        .collect::<Result<_, _>>()
        .map_err(sql)?;
    Ok((groups, allocations))
}

// 重启时只核对仍有归属的清仓成交。账户成交表已经按成交身份去重，手工补录没有报单归属。
pub fn closing_fills(
    path: &str,
    account: i64,
    executions: &HashSet<&str>,
) -> Result<HashMap<(String, String, bool), f64>, AnalysisError> {
    let mut result = HashMap::new();
    if executions.is_empty() {
        return Ok(result);
    }
    let db = open_reader(Path::new(path))?;
    let mut query = db.prepare(
        "SELECT t.execution_id, t.symbol, t.trade_volume,
                CAST(json_extract(t.extra,'$.direction') AS TEXT), coalesce(json_extract(t.extra,'$.offset_flag'),'')!=''
         FROM account_trade t JOIN execution_receipt r
           ON r.account_id=t.account_id AND r.execution_id=t.execution_id
         WHERE t.account_id=?1 AND t.execution_id IN (SELECT value FROM json_each(?2))
           AND r.kind='clear_positions' AND t.supplement IS NULL AND t.trade_volume>0
           AND t.symbol IS NOT NULL AND trim(json_extract(t.order_id,'$')) NOT IN ('', 'null')
           AND trim(json_extract(t.trade_id,'$')) NOT IN ('', 'null')
           AND upper(replace(json_extract(t.extra,'$.offset'),'_','')) IN ('CLOSE','CLOSETODAY','CLOSEYESTERDAY')"
    ).map_err(sql)?;
    let ids = serde_json::json!(executions).to_string();
    let mut rows = query.query(params![account, ids]).map_err(sql)?;
    while let Some(row) = rows.next().map_err(sql)? {
        let direction: Option<String> = row.get(3).map_err(sql)?;
        let direction = direction.as_deref();
        let native = crate::business_facts_ops::result_trades::ctp_direction(
            direction,
            row.get(4).map_err(sql)?,
        );
        let long = match native.or(direction) {
            Some("SELL") => true,
            Some("BUY") => false,
            _ => continue,
        };
        let key = (row.get(0).map_err(sql)?, row.get(1).map_err(sql)?, long);
        *result.entry(key).or_insert(0.) += row.get::<_, f64>(2).map_err(sql)?;
    }
    Ok(result)
}

pub fn exits(path: &str, account: i64, id: &str, count: u64) -> Result<String, AnalysisError> {
    let db = open_reader(Path::new(path))?;
    db.query_row(
        &crate::resident::exits_sql(),
        params![account, id, count],
        |r| r.get(0),
    )
    .map_err(sql)
}

pub fn archived(path: &str, account: i64, id: &str) -> Result<Option<String>, AnalysisError> {
    let conn = open_reader(Path::new(path))?;
    conn.query_row(
        "SELECT document FROM conditional_audit WHERE account_id=?1 AND group_id=?2",
        params![account, id],
        |r| r.get(0),
    )
    .optional()
    .map_err(sql)
}

pub struct Record {
    pub id: String,
    pub revision: i64,
    pub active: bool,
    pub symbol: String,
    pub execution: String,
    pub revoke_us: Option<i64>,
    pub document: String,
}

fn require_one(count: usize) -> Result<(), AnalysisError> {
    if count != 1 {
        return Err(AnalysisError::new(
            "CONFLICT",
            "条件单编号已存在或状态已变更",
        ));
    }
    Ok(())
}

// 主事务写入失败时，尽力保存原始决策。版本保持不变，重启后仍须完成正式提交。
pub fn stage(
    path: &str,
    account: i64,
    rows: &[(String, i64, String)],
) -> Result<(), AnalysisError> {
    let c = writer_scope::open_writer(Path::new(path))?;
    writer_scope::immediate(&c, || {
        for (id, rev, doc) in rows {
            require_one(c.execute("UPDATE conditional_group SET document=json_set(document,'$.pending_decision',json(?4))
            WHERE account_id=?1 AND group_id=?2 AND revision=?3",params![account,id,rev,doc]).map_err(sql)?)?;
        }
        Ok(())
    })
}

pub fn commit(
    path: &str,
    account: i64,
    rows: &[Record],
    changes: &mut Allocations,
) -> Result<(), AnalysisError> {
    let c = writer_scope::open_writer(Path::new(path))?;
    writer_scope::immediate(&c, || {
        for ((symbol, long), side) in changes {
            let statement = if side.revision == 0 {
                "INSERT OR IGNORE INTO conditional_allocation(account_id,symbol,long,revision,floor)
                 VALUES(?1,?2,?3,?4+1,?5)"
            } else {
                "UPDATE conditional_allocation SET revision=?4+1, floor=?5
                 WHERE account_id=?1 AND symbol=?2 AND long=?3 AND revision=?4"
            };
            require_one(
                c.execute(
                    statement,
                    params![account, symbol, long, side.revision, side.floor],
                )
                .map_err(sql)?,
            )?;
            side.revision += 1;
        }
        for row in rows {
            let statement = if row.revision == 1 {
                "INSERT OR IGNORE INTO conditional_group(
                    account_id,group_id,revision,symbol,execution_id,document
                 ) SELECT ?1,?2,?3,?4,?5,json_set(?6,'$.revision',?3)
                   WHERE NOT EXISTS (SELECT 1 FROM conditional_audit WHERE account_id=?1 AND group_id=?2)
                   AND EXISTS(SELECT 1 FROM account WHERE id=?1 AND archived_at_us IS NULL)"
            } else {
                "UPDATE conditional_group SET revision=?3,document=json_set(?6,'$.revision',?3)
                 WHERE account_id=?1 AND group_id=?2 AND revision=?3-1
                   AND symbol=?4 AND execution_id=?5"
            };
            require_one(
                c.execute(
                    statement,
                    params![
                        account,
                        row.id,
                        row.revision,
                        row.symbol,
                        row.execution,
                        row.document
                    ],
                )
                .map_err(sql)?,
            )?;
            if let Some(cutoff) = row.revoke_us {
                // 仅账户级策略需要恢复合约撤权时间。
                c.execute(
                    "UPDATE resident_state SET assignment=json_patch(assignment,json_object('timer_cutoffs',json_object(?2,?3)))
                     WHERE account_id=?1 AND symbol=''",
                    params![account, row.symbol, cutoff],
                )
                .map_err(sql)?;
            }
            if !row.active {
                // 先检查版本并写入最后一笔成交，再归档。任一步失败，整组恢复到上次提交。
                require_one(
                    c.execute(&archive_sql(), params![account, row.id, -1])
                        .map_err(sql)?,
                )?;
                require_one(
                    c.execute(
                        "DELETE FROM conditional_group WHERE account_id=?1 AND group_id=?2",
                        params![account, row.id],
                    )
                    .map_err(sql)?,
                )?;
            }
        }
        if rows.iter().any(|row| !row.active) {
            c.execute("DELETE FROM conditional_allocation WHERE account_id=?1
                AND (symbol,long) NOT IN (SELECT symbol,json_extract(document,'$.long') FROM conditional_group WHERE account_id=?1)",[account]).map_err(sql)?;
        }
        Ok(())
    })
}
