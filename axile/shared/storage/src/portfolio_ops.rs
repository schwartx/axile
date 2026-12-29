//! 组合配置、当前绑定上下文及试跑结果的原子保存。

use std::path::Path;

use rusqlite::{params, Connection, OptionalExtension, Row};
use serde_json::{json, Value};

use crate::error::AnalysisError;
use crate::{accounts, target_ops, writer_scope};

const COLUMNS: &str =
    "id,name,market,description,custom_calc_py_code,status,tag,updated_at_us,created_at_us,archived_at_us";
const UPDATE_FIELDS: [&str; 6] = [
    "name",
    "market",
    "description",
    "custom_calc_py_code",
    "status",
    "tag",
];

fn sql(error: rusqlite::Error) -> AnalysisError {
    AnalysisError::new("PORTFOLIO_SQL", error.to_string())
}

fn invalid(message: impl Into<String>) -> AnalysisError {
    AnalysisError::new("VALIDATION", message)
}

fn integer(request: &Value, key: &str) -> Result<i64, AnalysisError> {
    request[key]
        .as_i64()
        .ok_or_else(|| invalid(format!("缺少整数参数 {key}")))
}

fn text<'a>(request: &'a Value, key: &str) -> Result<&'a str, AnalysisError> {
    request[key]
        .as_str()
        .ok_or_else(|| invalid(format!("缺少文本参数 {key}")))
}

fn portfolio_row(row: &Row<'_>) -> rusqlite::Result<Value> {
    Ok(json!({
        "id": row.get::<_, i64>("id")?,
        "name": row.get::<_, String>("name")?,
        "market": row.get::<_, String>("market")?,
        "description": row.get::<_, Option<String>>("description")?,
        "custom_calc_py_code": row.get::<_, String>("custom_calc_py_code")?,
        "status": row.get::<_, Option<String>>("status")?,
        "tag": row.get::<_, Option<String>>("tag")?,
        "updated_at": crate::time_us::read(row, "updated_at_us")?,
        "created_at": crate::time_us::read(row, "created_at_us")?,
        "archived_at": crate::time_us::read_optional(row, "archived_at_us")?,
    }))
}

pub(crate) fn portfolio_on(
    connection: &Connection,
    portfolio_id: i64,
) -> Result<Option<Value>, AnalysisError> {
    connection
        .query_row(
            &format!("SELECT {COLUMNS} FROM portfolio WHERE id=?1"),
            [portfolio_id],
            portfolio_row,
        )
        .optional()
        .map_err(sql)
}

fn require_portfolio(connection: &Connection, id: i64) -> Result<Value, AnalysisError> {
    portfolio_on(connection, id)?.ok_or_else(|| AnalysisError::new("NOT_FOUND", "组合不存在"))
}

fn public_portfolio(connection: &Connection, mut portfolio: Value) -> Result<Value, AnalysisError> {
    let id = integer(&portfolio, "id")?;
    portfolio["account_id"] = json!(accounts::latest_account_on(connection, id)?);
    Ok(portfolio)
}

fn create_on(connection: &Connection, request: &Value) -> Result<Value, AnalysisError> {
    let portfolio = &request["portfolio"];
    let code = text(portfolio, "custom_calc_py_code")?;
    if code.trim().is_empty() {
        return Err(invalid("自定义组合计算函数不能为空"));
    }
    connection.execute(
        "INSERT INTO portfolio(name,market,description,custom_calc_py_code,status,tag,updated_at_us,created_at_us) VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
        params![text(portfolio, "name")?, text(portfolio, "market")?, portfolio["description"].as_str(), code,
            portfolio["status"].as_str(), portfolio["tag"].as_str(), crate::time_us::parse(text(portfolio, "updated_at")?).map_err(invalid)?, crate::time_us::parse(text(portfolio, "created_at")?).map_err(invalid)?],
    ).map_err(sql)?;
    let mut saved = require_portfolio(connection, connection.last_insert_rowid())?;
    saved["account_id"] = Value::Null;
    Ok(saved)
}

fn update_on(connection: &Connection, request: &Value) -> Result<Value, AnalysisError> {
    let id = integer(request, "portfolio_id")?;
    let existing = require_portfolio(connection, id)?;
    ensure_current(&existing)?;
    let changes = request["changes"]
        .as_object()
        .ok_or_else(|| invalid("组合更新载荷必须是对象"))?;
    if changes
        .keys()
        .any(|key| !UPDATE_FIELDS.contains(&key.as_str()))
    {
        return Err(invalid("组合更新包含未知字段"));
    }
    for (key, value) in changes {
        if matches!(key.as_str(), "name" | "market") && value.is_null() {
            return Err(invalid(format!("组合字段 {key} 不可清空")));
        }
        if !value.is_null() && !value.is_string() {
            return Err(invalid(format!("组合字段 {key} 必须是文本或空值")));
        }
    }
    if changes
        .get("market")
        .is_some_and(|market| market != &existing["market"])
    {
        let bound_signal: bool = connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM account a WHERE a.broker_type=?2 AND a.portfolio_id=?1)",
                params![id, accounts::SIGNAL_BROKER],
                |row| row.get(0),
            )
            .map_err(sql)?;
        if bound_signal {
            return Err(invalid("已绑定调仓信号账户的组合不可更改市场"));
        }
    }
    if let Some(code) = changes.get("custom_calc_py_code") {
        if code.as_str().is_none_or(|code| code.trim().is_empty()) {
            return Err(invalid("自定义组合计算函数不可清空"));
        }
    }
    if changes.is_empty() {
        return Ok(existing);
    }
    connection.execute(
        "UPDATE portfolio SET
        name=CASE WHEN json_type(?1,'$.name') IS NULL THEN name ELSE json_extract(?1,'$.name') END,
        market=CASE WHEN json_type(?1,'$.market') IS NULL THEN market ELSE json_extract(?1,'$.market') END,
        description=CASE WHEN json_type(?1,'$.description') IS NULL THEN description ELSE json_extract(?1,'$.description') END,
        custom_calc_py_code=CASE WHEN json_type(?1,'$.custom_calc_py_code') IS NULL THEN custom_calc_py_code ELSE json_extract(?1,'$.custom_calc_py_code') END,
        status=CASE WHEN json_type(?1,'$.status') IS NULL THEN status ELSE json_extract(?1,'$.status') END,
        tag=CASE WHEN json_type(?1,'$.tag') IS NULL THEN tag ELSE json_extract(?1,'$.tag') END,
        updated_at_us=?2 WHERE id=?3",
        params![Value::Object(changes.clone()).to_string(), crate::time_us::parse(text(request, "updated_at")?).map_err(invalid)?, id],
    ).map_err(sql)?;
    require_portfolio(connection, id)
}

fn delete_on(connection: &Connection, id: i64) -> Result<Value, AnalysisError> {
    require_portfolio(connection, id)?;
    if accounts::latest_account_on(connection, id)?.is_some() {
        return Err(AnalysisError::new(
            "CONFLICT",
            "该组合与账户关联，必须解绑才能删除组合",
        ));
    }
    connection
        .execute("DELETE FROM portfolio WHERE id=?1", [id])
        .map_err(sql)?;
    Ok(json!({"message": "成功删除组合"}))
}

fn ensure_current(portfolio: &Value) -> Result<(), AnalysisError> {
    if !portfolio["archived_at"].is_null() {
        return Err(AnalysisError::new("ARCHIVED", "组合已归档，请先恢复"));
    }
    Ok(())
}

fn archive_on(
    connection: &Connection,
    request: &Value,
    archive: bool,
) -> Result<Value, AnalysisError> {
    let id = integer(request, "portfolio_id")?;
    let portfolio = require_portfolio(connection, id)?;
    if !portfolio["archived_at"].is_null() == archive {
        return Ok(portfolio);
    }
    if archive {
        let bound: bool = connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM account a WHERE a.archived_at_us IS NULL AND a.portfolio_id=?1)",
                [id],
                |row| row.get(0),
            )
            .map_err(sql)?;
        if bound {
            return Err(AnalysisError::new(
                "ARCHIVED",
                "组合仍被未归档账户绑定，请先改绑、解绑或归档相关账户",
            ));
        }
    }
    let stamp = crate::time_us::parse(text(request, "updated_at")?).map_err(invalid)?;
    connection
        .execute(
            "UPDATE portfolio SET archived_at_us=?2,updated_at_us=?3 WHERE id=?1",
            params![id, archive.then_some(stamp), stamp],
        )
        .map_err(sql)?;
    public_portfolio(connection, require_portfolio(connection, id)?)
}

fn context_on(connection: &Connection, request: &Value) -> Result<Value, AnalysisError> {
    let id = integer(request, "portfolio_id")?;
    let portfolio = require_portfolio(connection, id)?;
    ensure_current(&portfolio)?;
    let explicit = request.get("account_id");
    let account_id = match explicit {
        Some(Value::Null) => None,
        Some(_) => Some(integer(request, "account_id")?),
        None => target_ops::target_account_on(connection, id, None)?,
    };
    let account = match account_id {
        None => Value::Null,
        Some(id) => accounts::current_snapshot_on(connection, id)?.ok_or_else(|| {
            AnalysisError::new(
                "NOT_FOUND",
                if explicit.is_some() {
                    "账户不存在"
                } else {
                    "绑定账户不存在"
                },
            )
        })?,
    };
    Ok(json!({"portfolio": portfolio, "account_id": account_id, "account": account}))
}

fn bound_context_on(connection: &Connection, request: &Value) -> Result<Value, AnalysisError> {
    let account_id = integer(request, "account_id")?;
    let account = accounts::current_snapshot_on(connection, account_id)?;
    let portfolio_id = account.as_ref().and_then(|a| a["portfolio_id"].as_i64());
    let portfolio = portfolio_id
        .map(|id| portfolio_on(connection, id))
        .transpose()?
        .flatten();
    if let Some(portfolio) = &portfolio {
        ensure_current(portfolio)?;
    }
    Ok(json!({"account": account, "portfolio_id": portfolio_id, "portfolio": portfolio}))
}

fn portfolio_target(connection: &Connection, id: i64) -> Result<Value, AnalysisError> {
    let exists = connection
        .prepare_cached("SELECT 1 FROM portfolio WHERE id=?1")
        .map_err(sql)?
        .exists([id])
        .map_err(sql)?;
    if !exists {
        return Err(AnalysisError::new("NOT_FOUND", "组合不存在"));
    }
    crate::target_view::portfolio(target_ops::latest_portfolio_target_snapshot(
        connection, id,
    )?)
}

fn portfolio_targets(connection: &Connection, request: &Value) -> Result<Value, AnalysisError> {
    let ids = request["ids"]
        .as_array()
        .ok_or_else(|| invalid("缺少组合 ID 列表"))?
        .iter()
        .map(|value| {
            value
                .as_i64()
                .filter(|id| *id > 0)
                .ok_or_else(|| invalid("无效的组合 ID"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let mut batch = target_ops::latest_portfolio_targets(connection, &ids);
    let mut targets = serde_json::Map::new();
    for id in ids {
        let snapshot = match &mut batch {
            Ok(rows) => rows
                .get(&id)
                .cloned()
                .ok_or_else(|| AnalysisError::new("NOT_FOUND", "组合不存在"))
                .and_then(crate::target_view::portfolio),
            // 单条历史记录损坏时逐条读取，保留其余卡片以及各自的错误。
            Err(_) => portfolio_target(connection, id),
        };
        let result = match snapshot {
            Ok(snapshot) => json!({"snapshot":snapshot}),
            Err(error) => json!({"error":error}),
        };
        targets.insert(id.to_string(), result);
    }
    Ok(Value::Object(targets))
}

/// 纯 HTTP 查询返回最终视图，由绑定层直接编码为 JSON 字节。
pub fn portfolio_query(path: &str, request: &Value) -> Result<Value, AnalysisError> {
    let connection = crate::storage_connection::open_reader(Path::new(path))?;
    connection.execute_batch("BEGIN DEFERRED;").map_err(sql)?;
    match text(request, "op")? {
        "list" => {
            let filter = if request["include_archived"] == true {
                ""
            } else if request["archived"] == true {
                " WHERE archived_at_us IS NOT NULL"
            } else {
                " WHERE archived_at_us IS NULL"
            };
            let names_only = request["names_only"] == true;
            let columns = if names_only { "id,name" } else { COLUMNS };
            let mut statement = connection
                .prepare(&format!("SELECT {columns} FROM portfolio{filter}"))
                .map_err(sql)?;
            let data = statement
                .query_map([], |row| {
                    if names_only {
                        Ok(json!({"id":row.get::<_, i64>(0)?, "name":row.get::<_, String>(1)?}))
                    } else {
                        portfolio_row(row)
                    }
                })
                .map_err(sql)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(sql)?;
            Ok(json!({"data": data}))
        }
        "get" => public_portfolio(
            &connection,
            require_portfolio(&connection, integer(request, "portfolio_id")?)?,
        ),
        "target_snapshot" => portfolio_target(&connection, integer(request, "portfolio_id")?),
        "target_snapshots" => portfolio_targets(&connection, request),
        _ => Err(invalid("未知组合查询")),
    }
}

/// 策略执行前只读取上下文；策略完成后一次写入组合和目标快照。
pub fn portfolio_operation(path: &str, request: &Value) -> Result<Value, AnalysisError> {
    let operation = text(request, "op")?;
    if matches!(
        operation,
        "context" | "bound_context" | "validation_context"
    ) {
        let connection = crate::storage_connection::open_reader(Path::new(path))?;
        connection.execute_batch("BEGIN DEFERRED;").map_err(sql)?;
        if operation == "validation_context" {
            let id = integer(request, "account_id")?;
            return accounts::current_snapshot_on(&connection, id)?
                .ok_or_else(|| AnalysisError::new("NOT_FOUND", "账户不存在"));
        }
        let (context, binding) = if operation == "context" {
            (context_on(&connection, request)?, "account_id")
        } else {
            (bound_context_on(&connection, request)?, "portfolio_id")
        };
        if request
            .get("expected_binding")
            .is_some_and(|id| id != &context[binding])
        {
            return Err(AnalysisError::new(
                "ACCOUNT_CONFLICT",
                "账户与组合的绑定已变化，请重新刷新",
            ));
        }
        return Ok(context);
    }
    let connection = writer_scope::open_writer(Path::new(path))?;
    writer_scope::immediate(&connection, || match operation {
        "create" => create_on(&connection, request),
        "update" => public_portfolio(&connection, update_on(&connection, request)?),
        "delete" => delete_on(&connection, integer(request, "portfolio_id")?),
        "archive" | "restore" => archive_on(&connection, request, operation == "archive"),
        _ => Err(invalid("未知组合操作")),
    })
}
