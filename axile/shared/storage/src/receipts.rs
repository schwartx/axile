//! 不可重放的受理证据。没有交易参数、出队或认领操作，只有账户进程能启动交易。
use crate::{
    error::AnalysisError,
    writer_scope::{immediate, open_writer},
};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use std::path::Path;
type Result<T> = std::result::Result<T, AnalysisError>;

fn sql(e: rusqlite::Error) -> AnalysisError {
    AnalysisError::new("DATABASE_RECEIPT", e.to_string())
}
fn invalid(msg: impl Into<String>) -> AnalysisError {
    AnalysisError::new("INVALID_REQUEST", msg.into())
}
fn text<'a>(r: &'a Value, key: &str) -> Result<&'a str> {
    r[key]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| invalid(format!("missing {key}")))
}
fn moment(r: &Value, key: &str) -> Result<i64> {
    crate::time_us::parse(text(r, key)?).map_err(invalid)
}

pub(crate) fn project(mut row: Value) -> Value {
    row["status"] = if !row["outcome"].is_null() {
        row["outcome"].clone()
    } else if !row["cancel_requested_at"].is_null() {
        json!("TERMINATING")
    } else {
        json!("RUNNING")
    };
    row
}
pub(crate) fn get(db: &Connection, key: &str) -> Result<Option<Value>> {
    let mut query = db
        .prepare_cached("SELECT * FROM execution_receipt WHERE execution_id=?1")
        .map_err(sql)?;
    let mut cursor = query.query([key]).map_err(sql)?;
    cursor
        .next()
        .map_err(sql)?
        .map(|r| crate::audit_ops::decode_row(r, "execution_receipt").map(project))
        .transpose()
}

pub fn lookup(path: &str, r: &Value) -> Result<Value> {
    crate::with_read_snapshot(Path::new(path), |db| {
        let key = text(r, "execution_id")?;
        if let Some(row) = get(db, key)? {
            return Ok(row);
        }
        let Some(account) = r["account_id"].as_i64() else {
            return Ok(Value::Null);
        };
        let alias:Option<String>=db.query_row("SELECT execution_id FROM execution_receipt WHERE account_id=? AND merged_ids IS NOT NULL AND EXISTS (SELECT 1 FROM json_each(merged_ids) WHERE value=?)",params![account,key],|row|row.get(0)).optional().map_err(sql)?;
        match alias {
            Some(id) => Ok(get(db, &id)?.unwrap_or_default()),
            None => Ok(Value::Null),
        }
    })
}

pub fn open(path: &str, r: &Value) -> Result<Value> {
    crate::with_read_snapshot(Path::new(path), |db| {
        let mut q=db.prepare("SELECT * FROM execution_receipt WHERE outcome IS NULL AND (?1 IS NULL OR account_id=?1) ORDER BY id").map_err(sql)?;
        let mut rows = q.query([r["account_id"].as_i64()]).map_err(sql)?;
        let mut items = Vec::new();
        while let Some(row) = rows.next().map_err(sql)? {
            items.push(project(crate::audit_ops::decode_row(
                row,
                "execution_receipt",
            )?));
        }
        Ok(Value::Array(items))
    })
}

/// 锁随文件句柄释放，保留文件以免跨进程同时锁住不同 inode。
pub fn lock_account(database: &Path, account: i64) -> std::io::Result<std::fs::File> {
    lock(database, &format!("account-{account}"))
}

pub fn lock_supervisor(database: &Path) -> std::io::Result<std::fs::File> {
    lock(database, "supervisor").map_err(|error| match error.kind() {
        std::io::ErrorKind::WouldBlock => {
            std::io::Error::new(error.kind(), "该数据库已有主进程在运行")
        }
        _ => error,
    })
}

fn lock(database: &Path, key: &str) -> std::io::Result<std::fs::File> {
    let database = database.canonicalize()?;
    let mut name = std::ffi::OsString::from(".");
    name.push(database.file_name().unwrap());
    name.push(format!(".{key}.lock"));
    let file = std::fs::OpenOptions::new()
        .read(true)
        .append(true)
        .create(true)
        .open(database.with_file_name(name))?;
    fs2::FileExt::try_lock_exclusive(&file)?;
    Ok(file)
}

pub fn recover_on_startup(path: &str, request: &Value) -> Result<Value> {
    let now = text(request, "created_at")?;
    let rows = open(path, &Value::Null)?;
    let accounts: std::collections::BTreeSet<_> = rows
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["account_id"].as_i64().unwrap())
        .collect();
    for id in accounts {
        let _lock = lock_account(Path::new(path), id)
            .map_err(|e| AnalysisError::caused_by("ACCOUNT_CONFLICT", e))?;
        recover_interrupted(path, &json!({"account_id":id,"created_at":now}))?;
    }
    Ok(Value::Null)
}

/// 账户独占锁或主管的回收锁内调用。只结算旧回执，绝不重发指令或推断撤单成功。
pub fn recover_interrupted(path: &str, request: &Value) -> Result<Value> {
    let account = request["account_id"]
        .as_i64()
        .ok_or_else(|| invalid("missing account"))?;
    let now = text(request, "created_at")?;
    let rows = open(path, request)?;
    for row in rows.as_array().unwrap() {
        let result = if row["status"] == "TERMINATING" {
            let mode = row["terminate_mode"].as_str().unwrap_or("graceful");
            json!({
                "task_status":"TERMINATED", "outcome":"terminated", "execution_kind":row["kind"],
                "termination":{
                    "reason":row["cancel_reason"], "mode":mode, "trigger":"operator",
                    "requested_at":row["cancel_requested_at"], "acked_at":null, "finished_at":now,
                    "cancel_attempted":false, "cancel_failed_order_ids":[], "forced":true,
                    "cancel_unconfirmed":mode=="cancel_pending", "cancel_details":{}, "cancel_outcomes":{}
                }
            })
        } else {
            json!({
                "task_status":"FAILED", "status":"FAILED", "outcome":"error", "execution_kind":row["kind"],
                "error":"上次执行中断，未自动续跑", "interrupt_reason":"process_interrupted",
                "outcome_reason":"process_interrupted"
            })
        };
        crate::execution_ops::persist_execution_state(
            path,
            &json!({
                "account_id":account, "execution_id":row["execution_id"], "raw_result":result,
                "is_success":0, "created_at":now, "input_id":uuid::Uuid::new_v4().to_string(),
                "result_input_id":uuid::Uuid::new_v4().to_string()
            }),
        )?;
    }
    Ok(Value::Null)
}

pub(crate) fn check_owner(db: &Connection, r: &Value) -> Result<i64> {
    let account = r["account_id"]
        .as_i64()
        .ok_or_else(|| invalid("missing account"))?;
    let valid:bool=db.query_row("SELECT EXISTS(SELECT 1 FROM account a JOIN account_connection_state s ON s.account_id=a.id WHERE a.id=? AND a.archived_at_us IS NULL AND s.instance_id=?)",
        params![account,text(r,"instance_id")?],|row|row.get(0)).map_err(sql)?;
    if !valid {
        return Err(AnalysisError::new(
            "ACCOUNT_CONFLICT",
            "账户已停用或实例失效",
        ));
    }
    Ok(account)
}

pub(crate) fn busy(db: &Connection, account: i64) -> Result<bool> {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM execution_receipt WHERE account_id=? AND outcome IS NULL)",
        [account],
        |row| row.get(0),
    )
    .map_err(sql)
}

/// 每户只允许一笔未收尾执行。清仓停调度与受理同事务。
pub fn accept(path: &str, r: &Value) -> Result<Value> {
    let db = open_writer(Path::new(path))?;
    immediate(&db, || {
        let account = check_owner(&db, r)?;
        let key = text(r, "execution_id")?;
        let kind = text(r, "kind")?;
        let step = r["supplement_step_id"].as_str();
        if busy(&db, account)? {
            return Ok(Value::Bool(false));
        }
        let source = text(r, "trigger_source")?;
        if kind != "clear_positions" && db.query_row("SELECT json_extract(execution,'$.decision.mode') IS 'strategy' FROM account_settings WHERE account_id=?1",[account],|row| row.get::<_,bool>(0)).map_err(sql)? {
            return Err(AnalysisError::new("ACCOUNT_CONFLICT","独立策略账户不能受理组合调仓"));
        }
        if kind == "clear_positions" {
            crate::accounts::stop_for_clear(&db, account, text(r, "created_at")?)?;
        } else if source == "scheduler" {
            let enabled: bool = db.query_row(
                "SELECT coalesce(json_extract(schedule,'$.is_started'),0) FROM account_settings WHERE account_id=?",
                [account], |row| row.get(0),
            ).map_err(sql)?;
            if !enabled {
                return Err(AnalysisError::new("SCHEDULE_STOPPED", "账户调度已停止"));
            }
        }
        // 复用历史请求别名列，仅供回包丢失后按请求标识查证，不合并执行。
        let aliases = r["command_id"].as_str().map(|id| json!([id]).to_string());
        db.execute("INSERT INTO execution_receipt(execution_id,account_id,kind,trigger_source,broker_type,algorithm,created_at_us,independent_request,merged_ids) VALUES(?,?,?,?,?,?,?,?,?)",
            params![key,account,kind,source,r["broker_type"].as_str(),r["algorithm"].as_str(),moment(r,"created_at")?,step.is_none(),aliases]).map_err(sql)?;
        if let Some(step) = step {
            crate::supplements::attach_step(&db, key, step, r)?;
        }
        Ok(Value::Bool(true))
    })
}

/// 开始时间和补发有效性同事务，避免与 Server 撤销计划交错。
pub fn start(path: &str, r: &Value) -> Result<Value> {
    let db = open_writer(Path::new(path))?;
    immediate(&db, || {
        let account = check_owner(&db, r)?;
        let key = text(r, "execution_id")?;
        let Some(independent) = db
            .query_row(
                "SELECT independent_request FROM execution_receipt
                 WHERE execution_id=? AND account_id=? AND started_at_us IS NULL
                   AND cancel_requested_at_us IS NULL AND outcome IS NULL",
                params![key, account],
                |row| row.get(0),
            )
            .optional()
            .map_err(sql)?
        else {
            return Ok(Value::Bool(false));
        };
        if !crate::supplements::validate_on(&db, r, key, account, independent)? {
            return Ok(Value::Bool(false));
        }
        let n=db.execute("UPDATE execution_receipt SET started_at_us=?,algorithm=coalesce(?,algorithm) WHERE execution_id=? AND account_id=? AND outcome IS NULL AND started_at_us IS NULL",
            params![moment(r,"started_at")?,r["algorithm"].as_str(),key,account]).map_err(sql)?;
        Ok(Value::Bool(n == 1))
    })
}

pub fn cancel(path: &str, r: &Value) -> Result<Value> {
    let db = open_writer(Path::new(path))?;
    immediate(&db, || {
        let key = text(r, "execution_id")?;
        let before_start: Option<bool> = db
            .query_row(
                "UPDATE execution_receipt SET cancel_requested_at_us=?,cancel_reason=?,terminate_mode=?
                 WHERE execution_id=? AND outcome IS NULL AND cancel_requested_at_us IS NULL
                 RETURNING started_at_us IS NULL",
                params![moment(r, "now")?, r["reason"].as_str(), text(r, "mode")?, key],
                |row| row.get(0),
            )
            .optional()
            .map_err(sql)?;
        if before_start == Some(true) && r["record"].is_object() {
            crate::execution_ops::persist_in(&db, &r["record"])?;
        }
        Ok(get(&db, key)?.unwrap_or_default())
    })
}

pub(crate) fn finished(db: &Connection, r: &Value) -> Result<bool> {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM execution_receipt
         WHERE execution_id=? AND account_id=? AND outcome IS NOT NULL)",
        params![r["execution_id"].as_str(), r["account_id"].as_i64()],
        |row| row.get(0),
    )
    .map_err(sql)
}

pub(crate) fn finish(db: &Connection, r: &Value) -> Result<()> {
    let key = text(r, "execution_id")?;
    let changed=db.execute("UPDATE execution_receipt SET outcome=?,finished_at_us=?,error=? WHERE execution_id=? AND account_id=? AND outcome IS NULL",
        params![text(r,"status")?,moment(r,"finished_at")?,r["error"].as_str(),key,r["account_id"].as_i64()]).map_err(sql)?;
    if changed == 1 {
        let row = get(db, key)?.expect("updated receipt");
        crate::supplements::finish_supplement_execution(db, &row, r)?;
    } else if get(db, key)?.is_some_and(|row| row["account_id"] != r["account_id"]) {
        return Err(invalid("execution account mismatch"));
    }
    Ok(())
}
