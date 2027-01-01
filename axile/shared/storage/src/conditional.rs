//! 一个组合是最小提交单位，子单、逐笔归属、执行意图和审计随组一起提交。
//! 运行表仅供恢复。核清后同一事务移入只读审计，组编号和接管关系继续生效。
use crate::{error::AnalysisError, storage_connection::open_reader, writer_scope};
use rusqlite::{params, Connection, OptionalExtension};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::Path,
};

fn sql(e: rusqlite::Error) -> AnalysisError {
    AnalysisError::caused_by("CONDITIONAL_STORAGE", e)
}

pub const SCHEMA: &str = "
CREATE TABLE conditional_group (
 account_id INTEGER NOT NULL REFERENCES account(id) ON DELETE CASCADE,
 group_id TEXT NOT NULL, revision INTEGER NOT NULL, symbol TEXT NOT NULL,
 execution_id TEXT NOT NULL, taken INTEGER NOT NULL, takeover TEXT NOT NULL,
 document TEXT NOT NULL, PRIMARY KEY(account_id,group_id)
);
CREATE INDEX ix_conditional_taken ON conditional_group(account_id,symbol,execution_id) WHERE taken=1;
CREATE TABLE conditional_audit (
 account_id INTEGER NOT NULL REFERENCES account(id) ON DELETE CASCADE,
 group_id TEXT NOT NULL, revision INTEGER NOT NULL, symbol TEXT NOT NULL,
 execution_id TEXT NOT NULL, taken INTEGER NOT NULL, takeover TEXT NOT NULL,
 document TEXT NOT NULL CHECK(json_extract(document,'$.state') IS 'closed'),
 PRIMARY KEY(account_id,group_id)
);
CREATE INDEX ix_conditional_audit_taken ON conditional_audit(account_id,symbol,execution_id) WHERE taken=1;
CREATE VIEW conditional_takeover AS
 SELECT account_id,symbol,execution_id,takeover FROM conditional_group WHERE taken=1
 UNION ALL
 SELECT account_id,symbol,execution_id,takeover FROM conditional_audit WHERE taken=1;";

pub(crate) const ALLOCATIONS: &str = "
CREATE TABLE conditional_allocation (
 account_id INTEGER NOT NULL REFERENCES account(id) ON DELETE CASCADE,
 symbol TEXT NOT NULL, long INTEGER NOT NULL, revision INTEGER NOT NULL,
 floor REAL NOT NULL CHECK (floor >= 0), credits TEXT NOT NULL,
 PRIMARY KEY(account_id,symbol,long)
);";

#[derive(Clone, Default, PartialEq, serde::Serialize)]
pub struct Allocation {
    #[serde(skip)]
    pub revision: i64,
    pub floor: f64,
    #[serde(rename = "floor_credits", skip_serializing_if = "BTreeMap::is_empty")]
    pub credited: BTreeMap<String, f64>,
}
pub type Allocations = HashMap<(String, bool), Allocation>;

// 归档只留交易证据，不保留连接指纹、底仓和在途状态。
const ARCHIVE: &str = "
INSERT INTO conditional_audit(account_id,group_id,revision,symbol,execution_id,taken,takeover,document)
SELECT account_id,group_id,revision,symbol,execution_id,taken,takeover,
       json_set(json_remove(document, '$.bound_key', '$.entry_done', '$.awaiting_fills',
                   '$.uncertain_cancel', '$.cancel_rejected', '$.cancel_backoff', '$.clear_pending', '$.pending'), '$.state','closed')
FROM conditional_group WHERE account_id=?1 AND group_id=?2";

pub(crate) fn require_inactive(c: &Connection, account: i64) -> Result<(), AnalysisError> {
    require_inactive_for(c, account, None)
}

pub(crate) fn require_inactive_for(
    c: &Connection,
    account: i64,
    symbol: Option<&str>,
) -> Result<(), AnalysisError> {
    if c.query_row(
        "SELECT EXISTS(SELECT 1 FROM conditional_group WHERE account_id=?1 AND (?2 IS NULL OR symbol=?2))",
        params![account,symbol],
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
) -> Result<(Vec<(String, Option<String>)>, Allocations), AnalysisError> {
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
    let mut sides = conn.prepare("SELECT symbol,long,revision,floor,credits FROM conditional_allocation WHERE account_id=?1").map_err(sql)?;
    let mut rows = sides.query([account]).map_err(sql)?;
    while let Some(r) = rows.next().map_err(sql)? {
        let credited = serde_json::from_str(&r.get::<_, String>(4).map_err(sql)?)
            .map_err(|e| AnalysisError::caused_by("CONDITIONAL_STORAGE", e))?;
        allocations.insert(
            (r.get(0).map_err(sql)?, r.get(1).map_err(sql)?),
            Allocation {
                revision: r.get(2).map_err(sql)?,
                floor: r.get(3).map_err(sql)?,
                credited,
            },
        );
    }
    let mut query = conn.prepare(
        "SELECT document, json_extract(document,'$.pending_decision') FROM conditional_group WHERE account_id=?1"
    ).map_err(sql)?;
    let groups = query
        .query_map([account], |r| Ok((r.get(0)?, r.get(1)?)))
        .map_err(sql)?
        .collect::<Result<_, _>>()
        .map_err(sql)?;
    Ok((groups, allocations))
}

// 重启时只读仍有归属的减仓执行，清仓和普通调仓分别核对。账户成交表已经按成交身份去重，手工补录没有报单归属。
pub fn closing_fills(
    path: &str,
    account: i64,
    executions: &HashSet<&str>,
    clearing: bool,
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
           AND (r.kind='clear_positions')=?3 AND t.supplement IS NULL AND t.trade_volume>0
           AND t.symbol IS NOT NULL AND trim(json_extract(t.order_id,'$')) NOT IN ('', 'null')
           AND trim(json_extract(t.trade_id,'$')) NOT IN ('', 'null')
           AND upper(replace(json_extract(t.extra,'$.offset'),'_','')) IN ('CLOSE','CLOSETODAY','CLOSEYESTERDAY')"
    ).map_err(sql)?;
    let ids = serde_json::json!(executions).to_string();
    let mut rows = query.query(params![account, ids, clearing]).map_err(sql)?;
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
    pub taken: bool,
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
                "INSERT OR IGNORE INTO conditional_allocation(account_id,symbol,long,revision,floor,credits)
                 VALUES(?1,?2,?3,?4+1,?5,?6)"
            } else {
                "UPDATE conditional_allocation SET revision=?4+1, floor=?5, credits=?6
                 WHERE account_id=?1 AND symbol=?2 AND long=?3 AND revision=?4"
            };
            let credits = serde_json::to_string(&side.credited)
                .map_err(|e| AnalysisError::caused_by("CONDITIONAL_STORAGE", e))?;
            require_one(
                c.execute(
                    statement,
                    params![account, symbol, long, side.revision, side.floor, credits],
                )
                .map_err(sql)?,
            )?;
            side.revision += 1;
        }
        for row in rows {
            let statement = if row.revision == 1 {
                "INSERT OR IGNORE INTO conditional_group(
                    account_id,group_id,revision,symbol,execution_id,taken,takeover,document
                 ) SELECT ?1,?2,?3,?4,?5,?6,json_extract(?7,'$.takeovers'),json_set(?7,'$.revision',?3)
                   WHERE NOT EXISTS (SELECT 1 FROM conditional_audit WHERE account_id=?1 AND group_id=?2)
                   AND EXISTS(SELECT 1 FROM account WHERE id=?1 AND archived_at_us IS NULL)"
            } else {
                "UPDATE conditional_group SET revision=?3,taken=?6,takeover=json_extract(?7,'$.takeovers'),document=json_set(?7,'$.revision',?3)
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
                        row.taken,
                        row.document
                    ],
                )
                .map_err(sql)?,
            )?;
            if let Some(cutoff) = row.revoke_us {
                // 与接管记录一起提交。旧回调即使稍后写入检查点也不能覆盖撤权时间。
                c.execute(
                    "UPDATE resident_state SET assignment=CASE WHEN symbol='' THEN
                       json_patch(assignment,json_object('timer_cutoffs',json_object(?2,?3)))
                     ELSE json_set(assignment,'$.timer_cutoff_us',?3) END
                     WHERE account_id=?1 AND symbol IN ('',?2)",
                    params![account, row.symbol, cutoff],
                )
                .map_err(sql)?;
            }
            if !row.active {
                // 先检查版本并写入最后一笔成交，再归档。任一步失败，整组恢复到上次提交。
                require_one(c.execute(ARCHIVE, params![account, row.id]).map_err(sql)?)?;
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

pub struct Takeovers {
    pub executions: HashSet<String>,
    pub symbols: HashSet<String>,
}

impl Takeovers {
    pub fn new(run: &str) -> Self {
        Self {
            executions: HashSet::from([run.to_owned()]),
            symbols: HashSet::new(),
        }
    }
}

// 补发步骤已受理。一次快照读出整条链及已接管的合约，包含已归档的接管记录。
pub fn supplement_takeovers(
    path: &str,
    account: i64,
    run: &str,
) -> Result<Takeovers, AnalysisError> {
    let c = open_reader(Path::new(path))?;
    let mut query = c
        .prepare(
            "WITH runs(id) AS (
                SELECT ?2 UNION
                SELECT a.execution_id FROM supplement_step a
                JOIN supplement_step b ON a.group_id=b.group_id
                WHERE b.execution_id=?2 AND a.execution_id IS NOT NULL
            )
            SELECT 0,id FROM runs
            UNION ALL
            SELECT 1,c.symbol FROM conditional_takeover c WHERE c.account_id=?1
            AND (c.execution_id IN runs OR EXISTS (
                SELECT 1 FROM json_each(c.takeover)
                WHERE value IN runs
            ))",
        )
        .map_err(sql)?;
    let mut rows = query.query(params![account, run]).map_err(sql)?;
    let mut taken = Takeovers::new(run);
    while let Some(row) = rows.next().map_err(sql)? {
        let target = if row.get::<_, bool>(0).map_err(sql)? {
            &mut taken.symbols
        } else {
            &mut taken.executions
        };
        target.insert(row.get(1).map_err(sql)?);
    }
    Ok(taken)
}
