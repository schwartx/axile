//! 传送只传播用户明确撤销的修正。范围裁剪和执行保留清理均不产生撤销记录。
use super::{err, files::Result, quote};
use rusqlite::{params, Connection};
use serde_json::Value;

const CREATE: &str = "CREATE TABLE IF NOT EXISTS main.transfer_correction(
    table_name TEXT NOT NULL,row_key TEXT NOT NULL,at_us INTEGER NOT NULL,
    revision INTEGER NOT NULL,removed INTEGER NOT NULL,PRIMARY KEY(table_name,row_key)
) WITHOUT ROWID";

pub(super) fn tracked(t: &str) -> bool {
    matches!(
        t,
        "account_manual_asset"
            | "account_manual_quote"
            | "account_manual_fee"
            | "account_income_adjustment"
    )
}

// 与修正同事务写入，重新采用同一主键也须推进版本。
pub(crate) fn record(
    c: &Connection,
    table: &str,
    key: Value,
    at: i64,
    removed: bool,
) -> Result<()> {
    c.execute_batch(CREATE).map_err(err)?;
    c.execute("INSERT INTO transfer_correction VALUES(?1,?2,?3,1,?4)
        ON CONFLICT(table_name,row_key) DO UPDATE SET revision=revision+1,removed=excluded.removed,at_us=excluded.at_us",
        params![table,key.to_string(),at,removed]).map_err(err)?;
    Ok(())
}

pub(super) fn present(c: &Connection, schema: &str) -> Result<bool> {
    c.query_row(&format!("SELECT EXISTS(SELECT 1 FROM {schema}.sqlite_schema WHERE type='table' AND name='transfer_correction')"),[],|row|row.get(0)).map_err(err)
}

pub(super) fn limit_snapshot(c: &Connection, start: i64, end: i64) -> Result<()> {
    if present(c, "main")? {
        c.execute("DELETE FROM transfer_correction
            WHERE CASE WHEN table_name='account_manual_fee' THEN json_extract(row_key,'$[0]') NOT IN (SELECT id FROM executerecord)
            ELSE at_us<?1 OR at_us>=?2 END", params![start,end]).map_err(err)?;
    }
    for (table, time) in [
        ("account_manual_asset", "observed_at_us"),
        ("account_manual_quote", "observed_at_us"),
        ("account_income_adjustment", "occurred_at_us"),
    ] {
        c.execute(
            &format!("DELETE FROM {table} WHERE {time}<?1 OR {time}>=?2"),
            params![start, end],
        )
        .map_err(err)?;
    }
    Ok(())
}

pub(super) fn copy_direct(c: &Connection, start: i64, end: i64) -> Result<()> {
    if present(c, "source")? {
        c.execute_batch(CREATE).map_err(err)?;
        c.execute("INSERT INTO main.transfer_correction SELECT * FROM source.transfer_correction
            WHERE CASE WHEN table_name='account_manual_fee' THEN json_extract(row_key,'$[0]') IN (SELECT id FROM selected)
            ELSE at_us>=?1 AND at_us<?2 END", params![start,end]).map_err(err)?;
    }
    Ok(())
}

pub(super) fn prepare(c: &Connection) -> Result<()> {
    c.execute_batch(CREATE).map_err(err)?;
    c.execute_batch(
        "CREATE TEMP TABLE changes AS SELECT * FROM main.transfer_correction WHERE 0;
        CREATE UNIQUE INDEX temp.change_key ON changes(table_name,row_key)",
    )
    .map_err(err)?;
    if present(c, "incoming")? {
        c.execute_batch("INSERT INTO changes SELECT * FROM incoming.transfer_correction")
            .map_err(err)?;
    }
    Ok(())
}

pub(super) fn apply(c: &Connection, name: &str, key: &str, hash: &str) -> Result<()> {
    let table = quote(name);
    // 已撤销的行可能没有业务实体。旧包和乱序重试也不能让它重新生效。
    let stale: bool = c.query_row(&format!(
        "SELECT EXISTS(SELECT 1 FROM changes i JOIN main.transfer_correction m USING(table_name,row_key)
         WHERE m.table_name=?1 AND (i.revision<m.revision OR (i.revision=m.revision AND i.removed<>m.removed)))
         OR EXISTS(SELECT 1 FROM incoming.{table} m JOIN main.transfer_correction v
         ON v.table_name=?1 AND v.row_key={key} WHERE v.removed AND NOT EXISTS(
         SELECT 1 FROM changes i WHERE i.table_name=?1 AND i.row_key=v.row_key AND NOT i.removed))"),
        [name], |row|row.get(0)).map_err(err)?;
    if stale {
        return Err(err(format!("修正版本过期或冲突: {name}")));
    }
    let inconsistent: bool = c
        .query_row(
            &format!(
                "SELECT EXISTS(SELECT 1 FROM incoming.{table} m JOIN changes i
            ON i.table_name=?1 AND i.row_key={key} WHERE i.removed)"
            ),
            [name],
            |row| row.get(0),
        )
        .map_err(err)?;
    if inconsistent {
        return Err(err(format!("修正内容与撤销记录冲突: {name}")));
    }
    let revoked = format!("SELECT row_key FROM changes WHERE table_name=?1 AND removed");
    let conflict: bool = c
        .query_row(
            &format!(
                "SELECT EXISTS(SELECT 1 FROM main.{table} m LEFT JOIN transfer_rows r
         ON r.table_name=?1 AND r.row_key={key}
         WHERE {key} IN ({revoked}) AND r.row_hash IS NOT {hash})"
            ),
            [name],
            |row| row.get(0),
        )
        .map_err(err)?;
    if conflict {
        return Err(err(format!("接收端存在独立新增或修改的数据: {name}")));
    }
    c.execute(
        &format!("DELETE FROM main.{table} AS m WHERE {key} IN ({revoked})"),
        [name],
    )
    .map_err(err)?;
    c.execute(
        &format!("DELETE FROM transfer_rows WHERE table_name=?1 AND row_key IN ({revoked})"),
        [name],
    )
    .map_err(err)?;
    c.execute(
        "INSERT OR REPLACE INTO main.transfer_correction SELECT * FROM changes WHERE table_name=?1",
        [name],
    )
    .map_err(err)?;
    Ok(())
}
