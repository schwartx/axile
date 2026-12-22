//! 历史页与 Python 查询共用读快照和错误码。
use std::path::Path;

use crate::error::AnalysisError;
use rusqlite::Connection;
use serde_json::Value;

pub use crate::audit_ops::{list_execution_artifacts_json, list_execution_events_json};
pub use crate::control_audit::{
    control_audit_events, control_audit_executions, control_audit_summary,
};
pub use crate::notifications::signal_records;

pub fn changes(path: &str, request: &Value) -> Result<Vec<u8>, AnalysisError> {
    crate::accounts::changes::list_json(path, request)
}

pub fn snapshot(
    path: &str,
    query: impl FnOnce(&Connection) -> Result<Value, String>,
) -> Result<Vec<u8>, AnalysisError> {
    let value = crate::with_read_snapshot_errors(
        Path::new(path),
        |connection| query(connection).map_err(AnalysisError::from),
        ("DATABASE_BEGIN", "DATABASE_CLOSE"),
    )?;
    serde_json::to_vec(&value).map_err(|e| AnalysisError::caused_by("ANALYSIS_ERROR", e))
}

type TraceEntry = (String, Option<String>);

fn meaning(row: &[TraceEntry]) -> Value {
    use serde_json::json;
    let method = row
        .iter()
        .find(|(site, _)| site.ends_with("\tenter"))
        .and_then(|(site, _)| site.split('\t').nth(1))
        .and_then(|name| name.rsplit("::").next())
        .unwrap_or("");
    let phase = match method {
        "start_engine" => "启动引擎",
        "advance" => "调度",
        "request" => "策略意图",
        "authorize_command" => "发送前检查",
        "respond" => "收到操作回执",
        "strategy_finished" => "策略结束",
        "stop_engine" => "请求停止",
        _ => method,
    };
    let mut actions = Vec::new();
    let mut result = None;
    let mut code = None;
    for (key, value) in row {
        let Some(value) = value.as_deref() else {
            continue;
        };
        if key.starts_with("engine\tboundary\t") {
            match key.rsplit('\t').next() {
                Some("DOC") => actions.push(value.trim()),
                Some("CODE") => code = Some(value),
                Some("RESULT") => {
                    result = Some(match (method, value) {
                        ("authorize_command", "true") => "允许发送",
                        ("authorize_command", "false") => "跳过发送",
                        ("authorize_command", "Err") => "检查失败",
                        _ => value,
                    })
                }
                _ => {}
            }
        }
    }
    json!({
        "method":method,"phase":phase,"actions":actions,"result":result,"code":code,
        "truncated":row.iter().any(|(site,_)| site == "TRUNCATED"),
    })
}

pub fn trace(
    root: &str,
    execution_id: &str,
    symbol: Option<&str>,
    order_id: Option<&str>,
    skip: i64,
    limit: i64,
) -> Result<Value, AnalysisError> {
    use rusqlite::{params, OpenFlags};
    use serde_json::json;
    let path = Path::new(root).join("trace.sqlite3");
    if !path.exists() {
        return Ok(json!({"available":false,"items":[]}));
    }
    let sql = |error| AnalysisError::caused_by("TRACE_READ", error);
    let connection =
        Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(sql)?;
    // 缺口没有执行归属，只能按所属流标记。
    let mut stmt = connection
        .prepare(
            "SELECT stream,pos,context,ts,state,evidence,
        EXISTS(SELECT 1 FROM record g WHERE g.stream=r.stream AND g.state='GAP')
        FROM record r WHERE run=?1 AND ((?2 IS NULL AND ?3 IS NULL) OR EXISTS(
        SELECT 1 FROM link WHERE record=r.id AND (?2 IS NULL OR symbol=?2)
        AND (?3 IS NULL OR order_id=?3))) ORDER BY ts,id LIMIT ?4 OFFSET ?5",
        )
        .map_err(sql)?;
    let mut rows = stmt
        .query(params![execution_id, symbol, order_id, limit, skip])
        .map_err(sql)?;
    let mut items = Vec::new();
    while let Some(row) = rows.next().map_err(sql)? {
        let data: String = row.get(5).map_err(sql)?;
        let evidence: Vec<TraceEntry> =
            serde_json::from_str(&data).map_err(|e| AnalysisError::caused_by("TRACE_READ", e))?;
        items.push(json!({
            "stream":row.get::<_,String>(0).map_err(sql)?,
            "pos":row.get::<_,i64>(1).map_err(sql)?,
            "context":row.get::<_,Option<i64>>(2).map_err(sql)?,
            "ts_us":row.get::<_,Option<i64>>(3).map_err(sql)?,
            "state":row.get::<_,String>(4).map_err(sql)?,
            "stream_gap":row.get::<_,bool>(6).map_err(sql)?,
            "meaning":meaning(&evidence),"evidence":evidence,
        }));
    }
    Ok(json!({"available":true,"items":items}))
}
