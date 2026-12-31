//! 一致快照、同源累积接收和确认后的历史清理。
use crate::error::AnalysisError;
use rusqlite::{functions::FunctionFlags, params, Connection};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::path::Path;

mod compatibility;
pub(crate) mod corrections;
mod direct;
mod files;
mod package;
mod raw;
mod state;

/// 主服务的在线接收与离线包共用路径、清单校验及持久化规则。
#[cfg(feature = "python")]
pub mod server {
    pub use super::files::{
        identity, mkdir, read_json, reject_links, remove_file, root, write_json, MAX_BYTES,
    };
    pub use super::package::Manifest;
    pub use super::transfer as run;
}

fn err(e: impl std::fmt::Display) -> AnalysisError {
    AnalysisError::new("TRANSFER", e.to_string())
}
fn text<'a>(v: &'a Value, key: &str) -> Result<&'a str, AnalysisError> {
    v[key].as_str().ok_or_else(|| err(format!("缺少 {key}")))
}
fn quote(s: &str) -> String {
    format!("\"{}\"", s.replace('"', "\"\""))
}
fn tables(c: &Connection, schema: &str) -> Result<Vec<String>, AnalysisError> {
    let mut s=c.prepare(&format!("SELECT name FROM {schema}.sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%' AND name NOT LIKE 'transfer_%' ORDER BY name")).map_err(err)?;
    let rows = s.query_map([], |r| r.get(0)).map_err(err)?;
    rows.collect::<Result<Vec<_>, _>>().map_err(err)
}
fn busy(c: &Connection) -> Result<bool, AnalysisError> {
    c.query_row(
        "SELECT EXISTS(SELECT 1 FROM execution_receipt WHERE outcome IS NULL) OR EXISTS(SELECT 1 FROM supplement_group WHERE status IN ('active','cancelling'))",
        [],
        |row| row.get(0),
    )
    .map_err(err)
}
fn idle(c: &Connection) -> Result<(), AnalysisError> {
    if busy(c)? {
        return Err(err("存在运行中的执行或补单"));
    }
    Ok(())
}
fn excluded(t: &str) -> bool {
    matches!(
        t,
        "alembic_version"
            | "conditional_group"
            | "resident_state"
            | "resident_order"
            | "axon_alembic_version"
            | "ctp_settlement_statement"
            | "account_income_statement"
    ) || t.starts_with("analysis_")
        || t == "account_analysis"
        || t.starts_with("account_connection")
        || t.starts_with("accountruntime")
        || t.contains("notification")
        || t.starts_with("time_check")
}
fn records(c: &Connection) -> Result<Value, AnalysisError> {
    let mut s = c
        .prepare(
            "SELECT execution_id FROM executerecord WHERE execution_id IS NOT NULL ORDER BY id",
        )
        .map_err(err)?;
    let v = s
        .query_map([], |r| r.get::<_, String>(0))
        .map_err(err)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(err)?;
    Ok(json!(v))
}
pub fn transfer(path: &str, request: &Value) -> Result<Value, AnalysisError> {
    let lease = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(files::root(path)?.join(".transfer.lock"))
        .map_err(err)?;
    fs2::FileExt::try_lock_exclusive(&lease).map_err(|_| err("另一项数据传送仍在执行"))?;
    let root = files::root(path)?;
    // With the process lease held, these private staging directories have no surviving writer.
    for (parent, prefix) in [
        (root.clone(), "receive-"),
        (root.join("outbox"), ".export-"),
    ] {
        if !parent.exists() {
            continue;
        }
        for entry in std::fs::read_dir(parent).map_err(err)? {
            let entry = entry.map_err(err)?;
            if entry.file_type().map_err(err)?.is_dir()
                && entry.file_name().to_string_lossy().starts_with(prefix)
            {
                std::fs::remove_dir_all(entry.path()).map_err(err)?;
            }
        }
    }
    match text(request, "action")? {
        "prepare_direct" => direct::prepare(path, request),
        "direct_file" => direct::file(path, request),
        "import_direct" => direct::receive(path, request),
        "export_package" => package::export(path, request),
        "import_package" => package::import(path, request),
        "acknowledge" => state::acknowledge(path, request),
        "cleanup_acknowledged" => state::cleanup_acknowledged(path, request),
        "cancel_package" => state::cancel(path, request),
        "prepare_package" => state::prepare(path, request),
        "prune_recordings" => state::prune_recordings_request(path, request),
        "export" => export_snapshot(path, request),
        "import" => import_snapshot(path, request),
        "prune" => prune_history(path, request),
        _ => Err(err("未知传送操作")),
    }
}

fn snapshot_file(source: &Path, target: &Path) -> Result<(), AnalysisError> {
    if target.exists() {
        return Err(err("快照文件已存在"));
    }
    let source = Connection::open_with_flags(source, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(err)?;
    let mut dest = Connection::open(target).map_err(err)?;
    let backup = rusqlite::backup::Backup::new(&source, &mut dest).map_err(err)?;
    backup
        .run_to_completion(128, std::time::Duration::from_millis(10), None)
        .map_err(err)?;
    drop(backup);
    dest.execute_batch("PRAGMA wal_checkpoint(TRUNCATE); PRAGMA journal_mode=DELETE")
        .map_err(err)?;
    Ok(())
}

fn export_snapshot(path: &str, request: &Value) -> Result<Value, AnalysisError> {
    let target = Path::new(text(request, "snapshot")?);
    if target.exists() {
        return Err(err("快照已存在"));
    }
    snapshot_file(Path::new(path), target)?;
    let c = Connection::open(target).map_err(err)?;
    // 原文可能属于已删除的账户，清除快照中的正文和残留页，保留已采用的账户事实。
    c.execute_batch("PRAGMA foreign_keys=ON; PRAGMA secure_delete=ON; BEGIN IMMEDIATE; DELETE FROM ctp_settlement_statement; DELETE FROM account_income_statement")
        .map_err(err)?;
    let start = request["start_us"].as_i64().unwrap_or(0);
    let end = request["end_us"]
        .as_i64()
        .ok_or_else(|| err("缺少截止时间"))?;
    // 删除只发生于独立快照，运行中的源数据库不受影响。
    c.execute("DELETE FROM executerecord WHERE created_at_us<?1 OR created_at_us>=?2 OR execution_id IN (SELECT execution_id FROM execution_receipt WHERE outcome IS NULL)",params![start,end]).map_err(err)?;
    // 传送只复制已结束的审计。暂停调度不会停止接收端的条件单引擎。
    c.execute_batch(
        "DELETE FROM conditional_group; DELETE FROM resident_state; DELETE FROM resident_order;",
    )
    .map_err(err)?;
    corrections::limit_snapshot(&c, start, end)?;
    c.execute("DELETE FROM execution_receipt WHERE outcome IS NULL OR created_at_us<?1 OR created_at_us>=?2",params![start,end]).map_err(err)?;
    c.execute(
        "DELETE FROM supplement_group WHERE status IN ('active','cancelling')",
        [],
    )
    .map_err(err)?;
    c.execute("DELETE FROM account_trade WHERE NOT EXISTS (
        SELECT 1 FROM executerecord e WHERE e.account_id=account_trade.account_id AND e.execution_id=account_trade.execution_id)
        AND (trade_time_us IS NULL OR trade_time_us<?1 OR trade_time_us>=?2)",params![start,end]).map_err(err)?;
    for table in ["execution_event", "execution_artifact"] {
        c.execute(&format!("DELETE FROM {} WHERE execution_id NOT IN (SELECT execution_id FROM executerecord WHERE execution_id IS NOT NULL)",quote(table)),[]).map_err(err)?;
    }
    c.execute_batch("COMMIT; PRAGMA wal_checkpoint(TRUNCATE); PRAGMA journal_mode=DELETE")
        .map_err(err)?;
    Ok(json!({"executions":records(&c)?}))
}

fn merge_table(c: &Connection, t: &str, defer_asset_link: bool) -> Result<(), AnalysisError> {
    let table = quote(t);
    if !corrections::tracked(t)
        && !c
            .query_row(
                &format!("SELECT EXISTS(SELECT 1 FROM incoming.{table})"),
                [],
                |r| r.get::<_, bool>(0),
            )
            .map_err(err)?
    {
        return Ok(());
    }
    // UPSERT 保留旧历史，不以 REPLACE 触发父行删除与级联。
    let mut info = c
        .prepare(&format!("PRAGMA main.table_info({table})"))
        .map_err(err)?;
    let cols = info
        .query_map([], |r| Ok((r.get::<_, String>(1)?, r.get::<_, i64>(5)?)))
        .map_err(err)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(err)?;
    let keys = cols
        .iter()
        .filter(|(_, pk)| *pk > 0)
        .map(|(name, _)| quote(name))
        .collect::<Vec<_>>();
    if keys.is_empty() {
        return Err(err(format!("表缺少主键: {t}")));
    }
    let join = keys
        .iter()
        .map(|key| format!("m.{key} IS i.{key}"))
        .collect::<Vec<_>>()
        .join(" AND ");
    let row_key = format!(
        "json_array({})",
        keys.iter()
            .map(|k| format!("m.{k}"))
            .collect::<Vec<_>>()
            .join(",")
    );
    let values = format!(
        "json_array({})",
        cols.iter()
            .map(|(n, _)| format!("m.{}", quote(n)))
            .collect::<Vec<_>>()
            .join(",")
    );
    let row_hash = format!("transfer_hash({values})");
    // CROSS JOIN 固定本批为外层，让冲突检查和摘要更新按主键查接收库。
    let matched = format!("incoming.{table} i CROSS JOIN main.{table} m ON {join}");
    // 旧版升级可能保留迁移前的接收摘要。仅对不匹配行检查旧格式，
    // 成功合并后仍由同一事务统一写入当前摘要。
    {
        let mut stmt = c
            .prepare(&format!(
                "SELECT r.row_hash,{values} FROM {matched}
                  LEFT JOIN transfer_rows r ON r.table_name=?1 AND r.row_key={row_key}
                  WHERE r.row_hash IS NOT {row_hash}"
            ))
            .map_err(err)?;
        let mut rows = stmt.query([t]).map_err(err)?;
        while let Some(row) = rows.next().map_err(err)? {
            let expected: Option<String> = row.get(0).map_err(err)?;
            let current: String = row.get(1).map_err(err)?;
            if !expected.is_some_and(|hash| compatibility::verified_previous(t, &current, &hash)) {
                return Err(err(format!("接收端存在独立新增或修改的数据: {t}")));
            }
        }
    }
    if corrections::tracked(t) {
        corrections::apply(c, t, &row_key, &row_hash)?;
    }
    let updates = cols
        .iter()
        .filter(|(_, pk)| *pk == 0)
        .map(|(n, _)| format!("{0}=excluded.{0}", quote(n)))
        .collect::<Vec<_>>()
        .join(",");
    let conflict = if t == "account_cash_flow" {
        let difference = cols
            .iter()
            .map(|(name, _)| format!("i.{0} IS NOT m.{0}", quote(name)))
            .collect::<Vec<_>>()
            .join(" OR ");
        let ambiguous: bool = c
            .query_row(
                &format!(
            "SELECT EXISTS(SELECT 1 FROM {matched} WHERE i.revision=m.revision AND ({difference}))"
        ),
                [],
                |r| r.get(0),
            )
            .map_err(err)?;
        if ambiguous {
            return Err(err("同一版本的出入金内容冲突"));
        }
        format!("DO UPDATE SET {updates} WHERE excluded.revision > account_cash_flow.revision")
    } else if updates.is_empty() {
        "DO NOTHING".to_owned()
    } else {
        format!("DO UPDATE SET {updates}")
    };
    let incoming = if defer_asset_link {
        cols.iter()
            .map(|(name, _)| {
                if name == "asset_fact_id" {
                    "NULL".to_owned()
                } else {
                    quote(name)
                }
            })
            .collect::<Vec<_>>()
            .join(",")
    } else {
        "*".into()
    };
    c.execute_batch(&format!(
        "INSERT INTO main.{table} SELECT {incoming} FROM incoming.{table} WHERE true ON CONFLICT ({}) {conflict}",
        keys.join(",")
    ))
    .map_err(err)?;
    if t == "account_settings" {
        c.execute(
            "UPDATE account_settings SET schedule=json_set(schedule,'$.is_started',json('false'))",
            [],
        )
        .map_err(err)?;
    }
    if t == "account_control_session" {
        // 源端活跃会话在接收端只有历史观测；不能由本机启动恢复再次改写。
        c.execute(
            "UPDATE account_control_session SET status='incomplete' WHERE status='active' AND id IN (SELECT id FROM incoming.account_control_session)",
            [],
        )
        .map_err(err)?;
    }
    c.execute(
        &format!(
            "INSERT INTO transfer_rows SELECT ?1,{row_key},{row_hash} FROM {matched} WHERE true
                  ON CONFLICT(table_name,row_key) DO UPDATE SET row_hash=excluded.row_hash"
        ),
        [t],
    )
    .map_err(err)?;
    Ok(())
}

fn register_transfer_hash(c: &Connection) -> Result<(), AnalysisError> {
    c.create_scalar_function(
        "transfer_hash",
        1,
        FunctionFlags::SQLITE_DETERMINISTIC,
        |context| {
            Ok(format!(
                "{:x}",
                Sha256::digest(context.get::<String>(0)?.as_bytes())
            ))
        },
    )
    .map_err(err)?;
    Ok(())
}

fn is_receiver(c: &Connection) -> Result<bool, AnalysisError> {
    let receiver: bool = c.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='transfer_rows')",
        [], |row| row.get(0),
    ).map_err(err)?;
    Ok(receiver)
}

pub(crate) fn ownership_hashes(c: &Connection, before: bool) -> Result<(), AnalysisError> {
    migration_hashes(
        c,
        before,
        &[
            ("account_trade", "account_id,trade_key"),
            ("account_income_adjustment", "account_id,external_id"),
            ("execution_extension", "record_id"),
        ],
    )
}

// 只更新与上次接收内容一致的校验记录，独立修改仍会触发冲突。
pub(crate) fn migration_hashes(
    c: &Connection,
    before: bool,
    tables: &[(&str, &str)],
) -> Result<(), AnalysisError> {
    if !is_receiver(c)? {
        return Ok(());
    }
    register_transfer_hash(c)?;
    if before {
        c.execute_batch(
            "CREATE TEMP TABLE migration_receipts(receipt_table TEXT,receipt_key TEXT, PRIMARY KEY(receipt_table,receipt_key)) WITHOUT ROWID",
        )
        .map_err(err)?;
    }
    for &(table, key) in tables {
        let cols: String = c
            .query_row(
                "SELECT group_concat(name,',' ORDER BY cid) FROM pragma_table_info(?1)",
                [table],
                |r| r.get(0),
            )
            .map_err(err)?;
        let query = if before {
            format!("INSERT INTO migration_receipts SELECT ?1,row_key FROM {table} JOIN transfer_rows ON table_name=?1 AND row_key=json_array({key}) WHERE row_hash=transfer_hash(json_array({cols}))")
        } else {
            format!("UPDATE transfer_rows SET row_hash=transfer_hash(json_array({cols})) FROM {table} JOIN migration_receipts ON receipt_table=?1 AND receipt_key=json_array({key}) WHERE table_name=receipt_table AND row_key=receipt_key")
        };
        c.execute(&query, [table]).map_err(err)?;
    }
    if !before {
        c.execute_batch("DROP TABLE migration_receipts")
            .map_err(err)?;
    }
    Ok(())
}

pub(crate) fn migrate_trade_hashes(c: &Connection, upgrade: bool) -> Result<(), AnalysisError> {
    if !is_receiver(c)? {
        return Ok(());
    }
    register_transfer_hash(c)?;
    let digest = |table: &str| -> Result<String, AnalysisError> {
        c.query_row(
            "SELECT group_concat(?1||'.'||name,',' ORDER BY cid) FROM pragma_table_info(?1)",
            [table],
            |r| r.get(0),
        )
        .map_err(err)
    };
    for (old, new, join, old_key, new_key) in [
        ("business_trade","account_trade","business_trade.record_id=account_trade.record_id AND business_trade.path=account_trade.path","business_trade.record_id,business_trade.path","account_trade.account_id,account_trade.trade_key"),
        ("account_external_trade","account_trade","account_external_trade.account_id=account_trade.account_id AND account_trade.trade_key='supplement:'||account_external_trade.trade_key","account_external_trade.account_id,account_external_trade.trade_key","account_trade.account_id,account_trade.trade_key"),
        ("order_recovery","execution_event","execution_event.event_uid='legacy-recovery:'||order_recovery.id","order_recovery.id","execution_event.id")
    ] {
        let (from,to,before,after)=if upgrade {(old,new,old_key,new_key)} else {(new,old,new_key,old_key)};
        let matched=format!("{old} JOIN {new} ON {join}");
        c.execute(&format!("INSERT INTO transfer_rows SELECT ?2,json_array({after}),transfer_hash(json_array({})) FROM {matched}
            JOIN transfer_rows r ON r.table_name=?1 AND r.row_key=json_array({before})
            WHERE r.row_hash=transfer_hash(json_array({}))",digest(to)?,digest(from)?),[from,to]).map_err(err)?;
        c.execute(&format!("DELETE FROM transfer_rows WHERE table_name=?1 AND row_key IN (SELECT json_array({before}) FROM {matched})"),[from]).map_err(err)?;
    }
    Ok(())
}

// 只迁移仍与上次接收内容一致的行，保留接收端的独立修改冲突检查。
pub(crate) fn migrate_binding_hashes(c: &Connection, upgrade: bool) -> Result<(), AnalysisError> {
    if !is_receiver(c)? {
        return Ok(());
    }
    register_transfer_hash(c)?;
    let binding = (
        "portfolioaccount",
        "json_array(b.account_id,b.portfolio_id,b.created_at_us,b.id)",
    );
    let change = (
        "account_change",
        "json_array(h.id,h.change_id,h.account_id,h.field,h.old_value,h.new_value,h.created_at_us)",
    );
    let ((from, before), (to, after)) = if upgrade {
        (binding, change)
    } else {
        (change, binding)
    };
    c.execute(
        &format!(
            "INSERT INTO transfer_rows(table_name,row_key,row_hash)
        SELECT ?2,r.row_key,transfer_hash({after}) FROM transfer_rows r
        JOIN portfolioaccount b ON b.id=json_extract(r.row_key,'$[0]')
        JOIN account_change h ON h.id=b.id
        WHERE r.table_name=?1 AND r.row_hash=transfer_hash({before})"
        ),
        [from, to],
    )
    .map_err(err)?;
    c.execute("DELETE FROM transfer_rows WHERE table_name=?1", [from])
        .map_err(err)?;
    Ok(())
}

fn import_snapshot(path: &str, request: &Value) -> Result<Value, AnalysisError> {
    let source = text(request, "source_id")?;
    let c = Connection::open(path).map_err(err)?;
    register_transfer_hash(&c)?;
    c.execute_batch("PRAGMA foreign_keys=ON; PRAGMA busy_timeout=5000")
        .map_err(err)?;
    idle(&c)?;
    let started: i64 = c
        .query_row(
            "SELECT count(*) FROM account_settings WHERE json_extract(schedule,'$.is_started')=1",
            [],
            |r| r.get(0),
        )
        .map_err(err)?;
    if started > 0 {
        return Err(err("接收前请暂停本机账户调度"));
    }
    c.execute(
        "ATTACH DATABASE ?1 AS incoming",
        [text(request, "snapshot")?],
    )
    .map_err(err)?;
    let mut dest = tables(&c, "main")?;
    if dest != tables(&c, "incoming")? {
        return Err(err("数据结构不同，请先安装匹配版本"));
    }
    for t in &dest {
        let schema = |db: &str| {
            c.query_row(
                &format!("SELECT sql FROM {db}.sqlite_master WHERE type='table' AND name=?1"),
                [t],
                |r| r.get::<_, String>(0),
            )
            .map_err(err)
        };
        if !compatibility::same_schema(t, &schema("main")?, &schema("incoming")?) {
            return Err(err(format!("表结构不匹配: {t}")));
        }
    }
    let tx = c.unchecked_transaction().map_err(err)?;
    let c = &tx;
    c.execute_batch("PRAGMA defer_foreign_keys=ON; CREATE TABLE IF NOT EXISTS transfer_origin(source TEXT PRIMARY KEY); CREATE TABLE IF NOT EXISTS transfer_rows(table_name TEXT NOT NULL,row_key TEXT NOT NULL,row_hash TEXT NOT NULL,PRIMARY KEY(table_name,row_key)) WITHOUT ROWID").map_err(err)?;
    let origin: Option<String> = c
        .query_row("SELECT source FROM transfer_origin LIMIT 1", [], |r| {
            r.get(0)
        })
        .ok();
    if origin.as_deref().is_some_and(|s| s != source) {
        return Err(err("接收端已属于其他来源"));
    }
    if origin.is_none() {
        let count: i64 = c
            .query_row(
                "SELECT (SELECT count(*) FROM account)+(SELECT count(*) FROM portfolio)",
                [],
                |r| r.get(0),
            )
            .map_err(err)?;
        if count > 0 {
            return Err(err("首次接收需要空账户与组合，防止覆盖本机数据"));
        }
        c.execute("INSERT INTO transfer_origin VALUES(?1)", [source])
            .map_err(err)?;
    }
    let collision: bool = c
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM incoming.executerecord i CROSS JOIN main.executerecord m
         ON i.id=m.id WHERE m.execution_id IS NOT i.execution_id)",
            [],
            |r| r.get(0),
        )
        .map_err(err)?;
    if collision {
        return Err(err("执行记录身份冲突，接收端不能与发送端独立生成重叠记录"));
    }
    // 旧版传送可能复制过活动记录。只清理已经由同源审计终结的副本。
    c.execute_batch(
        "DELETE FROM conditional_group AS g
        WHERE EXISTS(SELECT 1 FROM transfer_rows WHERE table_name='conditional_group'
                    AND row_key=json_array(g.account_id,g.group_id)
                    AND row_hash IN (
                        transfer_hash(json_array(g.account_id,g.group_id,g.revision,g.symbol,g.execution_id,g.taken,g.takeover,g.document)),
                        transfer_hash(json_array(g.account_id,g.group_id,g.revision,1,g.symbol,g.execution_id,g.taken,g.takeover,g.document))
                    ))
          AND EXISTS(SELECT 1 FROM incoming.conditional_audit a
                    WHERE a.account_id=g.account_id AND a.group_id=g.group_id
                    AND a.execution_id=g.execution_id);",
    )
    .map_err(err)?;
    if c.query_row("SELECT EXISTS(SELECT 1 FROM conditional_group)", [], |r| {
        r.get::<_, bool>(0)
    })
    .map_err(err)?
    {
        return Err(err("接收端存在未核清的条件单，禁止合并账户数据"));
    }
    corrections::prepare(c)?;
    // Business triggers check owners immediately even when SQLite foreign keys are deferred.
    let parents = [
        "account",
        "execution_input",
        "executerecord",
        "account_asset_snapshot",
        "business_asset_snapshot",
        "execution_order_collection",
        "target_weight_snapshot",
    ];
    dest.sort_by_key(|table| {
        parents
            .iter()
            .position(|name| name == table)
            .unwrap_or(parents.len())
    });
    for t in dest.iter().filter(|t| !excluded(t)) {
        merge_table(c, t, t == "account_asset_snapshot")?;
    }
    // The snapshot owns the fact that it also references. Validate the link and hash
    // the final row only after both owners are present, within the same transaction.
    merge_table(c, "account_asset_snapshot", false)?;
    // 只有显式快照导入接口返回全部执行 ID，在线和文件传送使用清单回执。
    let result = if request["action"] == "import" {
        json!({"source_id":source,"executions":records(c)?})
    } else {
        Value::Null
    };
    // 传送使用独立连接。附件没有账户列，按执行归属合并通知，提交失败时不发布。
    #[cfg(feature = "runtime")]
    let evidence = c
        .prepare(
            "SELECT account_id FROM incoming.execution_event
             UNION SELECT r.account_id FROM incoming.execution_artifact a
             CROSS JOIN main.executerecord r ON r.execution_id=a.execution_id",
        )
        .map_err(err)?
        .query_map([], |row| Ok((row.get(0)?, "execution_event")))
        .map_err(err)?
        .collect::<Result<_, _>>()
        .map_err(err)?;
    tx.commit().map_err(err)?;
    #[cfg(feature = "runtime")]
    crate::changes::publish_import(Path::new(path), evidence);
    Ok(result)
}

fn prune_history(path: &str, request: &Value) -> Result<Value, AnalysisError> {
    let mut c = Connection::open(path).map_err(err)?;
    c.execute_batch("PRAGMA foreign_keys=ON; PRAGMA busy_timeout=5000")
        .map_err(err)?;
    let cutoff = request["cutoff_us"]
        .as_i64()
        .ok_or_else(|| err("缺少保留时间"))?;
    let ids = request["executions"]
        .as_array()
        .ok_or_else(|| err("缺少接收确认"))?;
    let tx = c
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(err)?;
    let c = &tx;
    idle(c)?;
    let mut removed = 0;
    let mut pending = false;
    for id in ids {
        let id = id.as_str().ok_or_else(|| err("无效执行 ID"))?;
        if let Some(revisions) = request["execution_digests"].as_object() {
            let Some(expected) = revisions.get(id).and_then(Value::as_str) else {
                continue;
            };
            // 尚未到期、或仍承担 ID 水位的记录留在清理队列。到期后重新校验版本。
            let waiting: bool = c
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM executerecord WHERE execution_id=?1
                  AND (created_at_us>=?2 OR id=(SELECT max(id) FROM executerecord)))",
                    params![id, cutoff],
                    |row| row.get(0),
                )
                .map_err(err)?;
            if waiting {
                pending = true;
                continue;
            }
            if direct::execution_digest(c, "main", id)? != expected {
                continue;
            }
        }
        let count=c.execute("DELETE FROM executerecord WHERE execution_id=?1 AND id<(SELECT MAX(id) FROM executerecord) AND created_at_us<?2 AND NOT EXISTS(SELECT 1 FROM execution_receipt WHERE execution_id=?1 AND outcome IS NULL)",params![id,cutoff]).map_err(err)?;
        if count > 0 {
            for table in ["execution_event", "execution_artifact", "execution_receipt"] {
                c.execute(
                    &format!(
                        "DELETE FROM {0} WHERE execution_id=?1 AND id<(SELECT MAX(id) FROM {0})",
                        quote(table)
                    ),
                    [id],
                )
                .map_err(err)?;
            }
        }
        removed += count;
    }
    tx.commit().map_err(err)?;
    Ok(json!({"removed_executions":removed,"cleanup_pending":pending}))
}
