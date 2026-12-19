//! 执行编排所需的有界证据读取；同一阶段共用只读快照。

use std::path::Path;

use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Map, Value};

use crate::business_facts_ops::{find_execution_input, result_symbols, summary_refs};
use crate::{business_detail, error::AnalysisError, storage_connection};

fn invalid(message: impl Into<String>) -> AnalysisError {
    AnalysisError::new("EXECUTION_READ_ERROR", message.into())
}

fn sql(error: rusqlite::Error) -> AnalysisError {
    invalid(error.to_string())
}

fn text<'a>(request: &'a Value, key: &str) -> Result<&'a str, AnalysisError> {
    request
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| invalid(format!("执行读取字段 {key} 必须是字符串")))
}

fn integer(request: &Value, key: &str) -> Result<i64, AnalysisError> {
    request
        .get(key)
        .and_then(Value::as_i64)
        .ok_or_else(|| invalid(format!("执行读取字段 {key} 必须是整数")))
}

fn record_on(
    connection: &Connection,
    execution_id: &str,
    account_id: Option<i64>,
) -> Result<Option<Map<String, Value>>, AnalysisError> {
    connection
        .query_row(
            "SELECT * FROM executerecord WHERE execution_id=?1
             AND (?2 IS NULL OR account_id=?2) ORDER BY id DESC LIMIT 1",
            params![execution_id, account_id],
            |row| Ok(business_detail::decode(row, "executerecord")),
        )
        .optional()
        .map_err(sql)?
        .transpose()
        .map_err(invalid)
}

pub(crate) fn record_status(
    connection: &Connection,
    record: &Map<String, Value>,
) -> Result<Value, AnalysisError> {
    let status = match record["task_status"].as_str() {
        Some(
            value @ ("QUEUED" | "RUNNING" | "TERMINATING" | "TERMINATED" | "SUCCEEDED" | "FAILED"
            | "SKIPPED" | "PARTIAL"),
        ) => value,
        Some(_) => return Err(invalid("unknown execution task status")),
        None => {
            if record["is_success"] == 1 {
                "SUCCEEDED"
            } else {
                "FAILED"
            }
        }
    };
    let symbols = result_symbols::read_outcome_symbols(
        connection,
        record["id"]
            .as_i64()
            .ok_or_else(|| invalid("执行记录身份无效"))?,
    )?;
    let optional_text = |name: &str| record[name].as_str().filter(|s| !s.trim().is_empty());
    let payload = json!({
        "execution_id":record["execution_id"], "account_id":record["account_id"],
        "execution_kind":record["execution_kind"].as_str().filter(|value| matches!(*value,"rebalance"|"clear_positions")),
        "status":status, "created_at":record["created_at"], "started_at":null,
        "finished_at":record["termination_finished_at"],
        "error":optional_text("display_error"),
        "output_status":optional_text("display_status"),
        "outcome":record["display_outcome"], "outcome_reason":record["display_outcome_reason"],
        "outcome_symbols":symbols, "record_id":record["id"], "is_success":record["is_success"],
        "cancel_requested_at":record["termination_requested_at"], "cancel_reason":record["termination_reason"],
        "terminate_mode":record["termination_mode"].as_str().filter(|value| matches!(*value,"graceful"|"cancel_pending")),
    });
    Ok(payload)
}

fn persisted_status(connection: &Connection, request: &Value) -> Result<Value, AnalysisError> {
    let id = text(request, "execution_id")?;
    let receipt = crate::receipts::get(connection, id)?;
    let active = receipt.as_ref().is_some_and(|value| {
        matches!(
            value["status"].as_str(),
            Some("QUEUED" | "RUNNING" | "TERMINATING")
        )
    });
    let record = if active {
        None
    } else {
        record_on(connection, id, None)?
    };
    let Some(record) = record else {
        return Ok(receipt.map(|value| json!({
            "execution_id":value["execution_id"], "account_id":value["account_id"],
            "execution_kind":value["kind"], "status":value["status"],
            "created_at":value["created_at"], "started_at":value["started_at"],
            "finished_at":value["finished_at"], "error":value["error"],
            "output_status":null, "record_id":null, "is_success":null,
            "cancel_requested_at":value["cancel_requested_at"], "cancel_reason":value["cancel_reason"],
            "terminate_mode":value["terminate_mode"],
        })).unwrap_or(Value::Null));
    };
    let mut payload = record_status(connection, &record)?;
    payload["finished_at"] = record["termination_finished_at"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(Value::from)
        .unwrap_or_else(|| record["created_at"].clone());
    if payload["status"] == "TERMINATED" {
        payload["error"] = Value::Null;
    }
    if payload["status"] == "PARTIAL" {
        if let Some(receipt) = receipt.filter(|value| {
            value["status"] == "FAILED" && value["error"].as_str().is_some_and(|s| !s.is_empty())
        }) {
            payload["status"] = json!("FAILED");
            payload["error"] = receipt["error"].clone();
            payload["output_status"] = json!("FAILED");
        }
    }
    Ok(payload)
}

fn input_target(connection: &Connection, input_id: &str) -> Result<Value, AnalysisError> {
    let (state, count): (String, Option<i64>) = connection
        .query_row(
            "SELECT curr_target_state,curr_target_count FROM execution_input WHERE id=?1",
            [input_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(sql)?
        .ok_or_else(|| invalid("Execution input does not exist"))?;
    if state == "absent" {
        return Ok(json!({"present":false,"target":null}));
    }
    if state == "null" || state == "invalid" {
        return Ok(json!({"present":true,"target":null}));
    }
    let mut statement = connection
        .prepare(
            "SELECT map_key,value FROM execution_input_target
        WHERE input_id=?1 AND role='curr_target' ORDER BY map_key",
        )
        .map_err(sql)?;
    let target = statement
        .query_map([input_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                json!(row.get::<_, Option<f64>>(1)?),
            ))
        })
        .map_err(sql)?
        .collect::<Result<Map<_, _>, _>>()
        .map_err(sql)?;
    if count != Some(target.len() as i64) {
        return Err(invalid("Incomplete frozen target facts"));
    }
    Ok(json!({"present":true,"target":target}))
}

fn sizing_context(connection: &Connection, input_id: &str) -> Result<Value, AnalysisError> {
    connection
        .query_row(
            "SELECT sizing_context_state,long_leverage,short_leverage,weight_precision
        FROM execution_input WHERE id=?1",
            [input_id],
            |row| {
                let state: String = row.get(0)?;
                let mut fields = Map::new();
                if state == "value" {
                    for (index, name) in [
                        (1, "long_leverage"),
                        (2, "short_leverage"),
                        (3, "weight_precision"),
                    ] {
                        if let Some(value) = row.get::<_, Option<f64>>(index)? {
                            fields.insert(name.into(), json!(value));
                        }
                    }
                }
                Ok(Value::Object(fields))
            },
        )
        .optional()
        .map_err(sql)?
        .ok_or_else(|| invalid("Execution input does not exist"))
}

fn last_target(connection: &Connection, request: &Value) -> Result<Value, AnalysisError> {
    let input: Option<Option<String>> = connection
        .query_row(
            "SELECT input_id FROM executerecord WHERE account_id=?1 AND is_success=1 AND result_staged=0
             ORDER BY id DESC LIMIT 1",
            [integer(request, "account_id")?],
            |row| row.get(0),
        )
        .optional()
        .map_err(sql)?;
    match input.flatten() {
        Some(input_id) => input_target(connection, &input_id),
        None => Ok(json!({"present":false,"target":null})),
    }
}

pub(crate) fn target_sizing_on(
    connection: &Connection,
    execution_id: &str,
    account_id: Option<i64>,
) -> Result<Value, AnalysisError> {
    let record: Option<(i64, Option<String>)> = if account_id.is_some() {
        connection
            .query_row(
                "SELECT id,input_id FROM executerecord WHERE execution_id=?1 AND account_id=?2
                 ORDER BY id DESC LIMIT 1",
                params![execution_id, account_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(sql)?
    } else {
        None
    };
    let mut statement = connection
        .prepare(
            "SELECT lower(artifact_type),schema_version FROM execution_artifact
             WHERE execution_id=?1 AND lower(artifact_type)='target_snapshot'",
        )
        .map_err(sql)?;
    let versions = statement
        .query_map([execution_id], |row| {
            Ok((row.get::<_, String>(0)?, json!(row.get::<_, i64>(1)?)))
        })
        .map_err(sql)?
        .collect::<Result<Map<_, _>, _>>()
        .map_err(sql)?;
    let mut input_id =
        summary_refs::read_artifact_input_id(connection, execution_id, "targets", account_id)?;
    if input_id.is_none() {
        input_id = record.as_ref().and_then(|(_, input_id)| input_id.clone());
    }
    if input_id.is_none() {
        if let Some(account_id) = account_id {
            input_id = find_execution_input(connection, account_id, execution_id)?;
        }
    }
    let target_context = match &input_id {
        Some(input_id) => sizing_context(connection, input_id)?,
        None => json!({}),
    };
    let record_id = record.as_ref().map(|(id, _)| *id);
    let sizings = match record_id {
        Some(record_id) => result_symbols::read_sizing_rows(connection, record_id)?,
        None => json!({}),
    };
    Ok(
        json!({"artifact_versions": versions, "record_id": record_id, "input_id": input_id,
        "target_context": target_context, "sizings": sizings}),
    )
}

fn pending_order_terminals(
    connection: &Connection,
    account_id: i64,
) -> Result<Value, AnalysisError> {
    // 从最近的起点按委托折叠变化。先筛账户检查点，避免每次按品种回扫所有历史执行。
    // 有成交但缺少最终记录时仍须恢复委托，即使检查点包含当时的预期仓位。
    // 已核对的组只有出现核对后的柜台终态才可能通过末尾的 HAVING。
    let mut statement = connection.prepare(
        "WITH checked AS (
            SELECT execution_id,symbol,max(id) AS id FROM order_recovery_history
            WHERE account_id=?1 AND kind='reconciled' GROUP BY execution_id,symbol
        ), last_exchange AS (
            SELECT execution_id,symbol,max(id) AS id FROM order_recovery_history
            WHERE account_id=?1 AND kind='terminal'
              AND json_type(details,'$.order.terminal_status')='text'
            GROUP BY execution_id,symbol
        ), settled AS MATERIALIZED (
            SELECT c.execution_id,c.symbol FROM checked c
            LEFT JOIN last_exchange t USING(execution_id,symbol)
            WHERE t.id IS NULL OR t.id<=c.id
        ), events AS MATERIALIZED (
            SELECT id,execution_id,algorithm,symbol,details FROM order_recovery_history
            WHERE account_id=?1 AND kind='checkpoint'
        ), checkpoints AS (
            SELECT id,execution_id,symbol,json_extract(details,'$.start_volume') AS start_volume,
                   row_number() OVER (PARTITION BY execution_id,symbol ORDER BY id DESC) AS rank
            FROM events WHERE json_type(details,'$.start_volume') IN ('integer','real')
              AND NOT EXISTS (SELECT 1 FROM settled z
                              WHERE z.execution_id=events.execution_id AND z.symbol=events.symbol)
        ), changes AS (
            SELECT e.execution_id,e.algorithm,e.symbol,json_extract(o.value,'$.order_id') AS order_id,
                   s.start_volume,o.value AS body,
                   row_number() OVER (PARTITION BY e.execution_id,e.symbol,json_extract(o.value,'$.order_id')
                                      ORDER BY e.id DESC) AS rank
            FROM checkpoints s JOIN events e ON e.execution_id=s.execution_id AND e.symbol=s.symbol
            JOIN json_each(e.details,'$.orders') o
            WHERE s.rank=1 AND e.id>=s.id
        ), current_orders AS (
            SELECT *,json_extract(body,'$.status') IN ('已成交','已撤销','已拒绝','已过期') AS terminal
            FROM changes WHERE rank=1
        ), recorded AS MATERIALIZED (
            SELECT r.execution_id,s.map_key AS symbol,json_extract(o.order_id,'$') AS order_id,
                   COALESCE(s.algorithm,'SINGLE-MAKER') AS algorithm,o.filled_volume,
                   o.status IN ('已成交','已撤销','已拒绝','已过期') AS terminal,
                   json_extract(o.extra,'$.terminal_confirmation_pending') AS pending
            FROM executerecord r JOIN execution_order o ON o.record_id=r.id
            CROSS JOIN execution_symbol_result s ON s.record_id=r.id AND o.path=s.path || '/orders'
            WHERE r.account_id=?1 AND o.kind='object'
              AND NOT EXISTS (SELECT 1 FROM settled z WHERE z.execution_id=r.execution_id AND z.symbol=s.map_key)
        ), exchange AS (
            SELECT id,execution_id,symbol,order_id,json_extract(details,'$.order') AS body,
                   json_extract(details,'$.order.filled_volume') AS filled,
                   row_number() OVER (PARTITION BY execution_id,symbol,order_id
                       ORDER BY json_extract(details,'$.order.filled_volume') DESC,id) AS rank
            FROM order_recovery_history WHERE account_id=?1 AND kind='terminal'
              AND json_type(details,'$.order.terminal_status')='text'
              AND NOT EXISTS (SELECT 1 FROM settled z
                              WHERE z.execution_id=order_recovery_history.execution_id AND z.symbol=order_recovery_history.symbol)
        ), candidates AS (
            SELECT execution_id,symbol,order_id,algorithm FROM current_orders
            UNION
            SELECT r.execution_id,r.symbol,r.order_id,r.algorithm FROM recorded r
            WHERE (r.pending=1 AND NOT r.terminal) OR EXISTS (
                SELECT 1 FROM exchange t WHERE t.rank=1 AND t.execution_id=r.execution_id
                  AND t.symbol=r.symbol AND t.order_id=r.order_id AND t.filled>r.filled_volume
            )
            UNION
            SELECT p.execution_id,p.symbol,p.order_id,p.algorithm FROM order_recovery_history p
            WHERE p.account_id=?1 AND p.kind='pending'
              AND NOT EXISTS (SELECT 1 FROM settled z WHERE z.execution_id=p.execution_id AND z.symbol=p.symbol)
              AND NOT EXISTS (
                  SELECT 1 FROM events e JOIN json_each(e.details,'$.orders') o
                  WHERE e.execution_id=p.execution_id AND e.symbol=p.symbol
                    AND json_extract(o.value,'$.order_id')=p.order_id
              )
        ), evidence AS (
            SELECT p.*,COALESCE(t.body,CASE WHEN o.terminal THEN
                       json_set(o.body,'$.terminal_status',json_extract(o.body,'$.status')) END) AS terminal_body,
                   c.id AS checked_id,t.id AS terminal_id,t.filled AS exchange_fill,
                   max(COALESCE(json_extract(o.body,'$.filled_volume'),0),COALESCE(r.filled_volume,0)) AS known_fill,
                   (NOT COALESCE(r.terminal,0) AND (o.order_id IS NULL OR NOT o.terminal
                      OR json_extract(o.body,'$.filled_volume')<>0)) AS pending
            FROM candidates p
            LEFT JOIN current_orders o USING(execution_id,symbol,order_id)
            LEFT JOIN recorded r USING(execution_id,symbol,order_id)
            LEFT JOIN exchange t ON t.execution_id=p.execution_id AND t.symbol=p.symbol
                 AND t.order_id=p.order_id AND t.rank=1
            LEFT JOIN checked c ON c.execution_id=p.execution_id AND c.symbol=p.symbol
            WHERE p.symbol IS NOT NULL AND p.order_id IS NOT NULL
        )
        SELECT p.execution_id,p.algorithm,p.symbol,json_group_object(p.order_id,json(p.terminal_body)),
               (SELECT json_object('start_volume',o.start_volume,'orders',json_group_array(json(o.body)))
                FROM current_orders o WHERE o.execution_id=p.execution_id AND o.symbol=p.symbol
                GROUP BY o.start_volume),
               (SELECT COALESCE(max(id),0) FROM exchange t WHERE t.execution_id=p.execution_id AND t.symbol=p.symbol)
        FROM evidence p WHERE p.pending OR p.exchange_fill>p.known_fill
        GROUP BY p.execution_id,p.symbol
        HAVING p.checked_id IS NULL OR max(CASE WHEN p.exchange_fill>p.known_fill
                THEN p.terminal_id END)>p.checked_id
        ORDER BY p.execution_id,p.symbol"
    ).map_err(sql)?;
    let rows = statement
        .query_map([account_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, i64>(5)?,
            ))
        })
        .map_err(sql)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(sql)?;
    let mut groups: Vec<Value> = Vec::new();
    for (execution, algorithm, symbol, pending, checkpoint, cursor) in rows {
        let recorded = recorded_order_position(connection, account_id, &execution, &symbol)?;
        let details = match checkpoint {
            Some(raw) => serde_json::from_str(&raw).map_err(|error| invalid(error.to_string()))?,
            None => recorded.clone(),
        };
        let pending: Value =
            serde_json::from_str(&pending).map_err(|error| invalid(error.to_string()))?;
        let mut group = json!({
            "execution_id": execution, "algorithm": algorithm, "symbol": symbol,
            "start_volume": details["start_volume"], "orders": details["orders"], "pending": pending,
        });
        if cursor > 0 {
            group["terminal_cursor"] = json!(cursor);
        }
        if !recorded.is_null() && recorded != details {
            group["recorded_position"] = recorded;
        }
        groups.push(group);
    }
    Ok(Value::Array(groups))
}

fn recorded_order_position(
    connection: &Connection,
    account_id: i64,
    execution: &str,
    symbol: &str,
) -> Result<Value, AnalysisError> {
    let recorded = connection.query_row(
        "SELECT json_object('start_volume',json_extract(s.audit_evidence,'$.unrecognized_fields.start_volume'),
                    'orders',(SELECT json_group_array(json_object(
                      'order_id',json_extract(o.order_id,'$'),'symbol',o.symbol,'direction',o.direction,
                      'order_type',o.order_type,'price',o.price,'volume',o.volume,'status',o.status,
                      'filled_volume',max(o.filled_volume,COALESCE((SELECT sum(t.trade_volume)
                         FROM business_trade t WHERE t.record_id=r.id AND t.collection_path=s.path || '/trades'
                         AND t.order_id=o.order_id),0))))
                  FROM execution_order o WHERE o.record_id=r.id AND o.path=s.path || '/orders' AND o.kind='object'))
         FROM executerecord r JOIN execution_symbol_result s ON s.record_id=r.id
         WHERE r.account_id=?1 AND r.execution_id=?2 AND s.map_key=?3
           AND json_type(s.audit_evidence,'$.unrecognized_fields.start_volume') IN ('integer','real')",
        params![account_id, execution, symbol], |row| row.get::<_, String>(0),
    ).optional().map_err(sql)?;
    recorded
        .map(|raw| serde_json::from_str(&raw))
        .transpose()
        .map(|value| value.unwrap_or(Value::Null))
        .map_err(|error| invalid(error.to_string()))
}

fn pending_positions(connection: &Connection, account_id: i64) -> Result<Value, AnalysisError> {
    // 新字段由既有审计证据无损保存；每个品种只采用最近一次持仓核对结论。
    let mut statement = connection.prepare(
                "WITH evidence AS (
                    SELECT s.map_key AS symbol,
                           json_extract(s.audit_evidence,'$.unrecognized_fields.expected_volume') AS expected,
                           json_extract(s.audit_evidence,'$.unrecognized_fields.position_confirmed') AS confirmed,
                           r.created_at_us AS observed_at,r.id AS record_id,0 AS evidence_id
                    FROM executerecord r JOIN execution_symbol_result s ON s.record_id=r.id
                    WHERE r.account_id=?1 AND s.node_kind='object'
                      AND json_type(s.audit_evidence,'$.unrecognized_fields.expected_volume') IN ('integer','real')
                    UNION ALL
                    SELECT p.key,p.value,0,a.created_at_us,0,a.id
                    FROM execution_receipt i JOIN execution_artifact a ON a.execution_id=i.execution_id
                    JOIN json_each(a.content,'$.positions') p
                    WHERE i.account_id=?1 AND a.artifact_type='POSITION_CONFIRMATION'
                      AND p.type IN ('integer','real')
                    UNION ALL
                    SELECT symbol,json_extract(details,'$.expected_volume'),0,occurred_at_us,0,id
                    FROM order_recovery_history WHERE account_id=?1
                      AND kind IN ('checkpoint','reconciled')
                      AND json_type(details,'$.expected_volume') IN ('integer','real')
                ), latest AS (
                    SELECT *,row_number() OVER (
                        PARTITION BY symbol ORDER BY observed_at DESC,record_id DESC,evidence_id DESC
                    ) AS rank FROM evidence
                ) SELECT symbol,expected FROM latest WHERE rank=1 AND confirmed=0"
            ).map_err(sql)?;
    let rows = statement
        .query_map([account_id], |row| {
            Ok((row.get::<_, String>(0)?, json!(row.get::<_, f64>(1)?)))
        })
        .map_err(sql)?
        .collect::<Result<Map<_, _>, _>>()
        .map_err(sql)?;
    Ok(Value::Object(rows))
}

pub(crate) fn pending_recovery(
    connection: &Connection,
    account: i64,
) -> Result<Value, AnalysisError> {
    Ok(json!({
        "pending_order_terminals":pending_order_terminals(connection,account)?,
        "pending_positions":pending_positions(connection,account)?
    }))
}

fn read_on(connection: &Connection, request: &Value) -> Result<Value, AnalysisError> {
    match text(request, "op")? {
        "pending_recovery" => {
            let account = integer(request, "account_id")?;
            pending_recovery(connection, account)
        }
        "detail" => {
            let Some(record) = record_on(
                connection,
                text(request, "execution_id")?,
                Some(integer(request, "account_id")?),
            )?
            else {
                return Ok(Value::Null);
            };
            let mut detail = crate::executions::detail(
                connection,
                integer(request, "account_id")?,
                record["id"]
                    .as_i64()
                    .ok_or_else(|| invalid("invalid record id"))?,
            )
            .map_err(invalid)?;
            let artifact = connection.query_row("SELECT content FROM execution_artifact WHERE execution_id=?1 AND upper(artifact_type)='ACCOUNT_SNAPSHOT_BEFORE'", [text(request,"execution_id")?], |r| r.get::<_,String>(0)).optional().map_err(sql)?;
            if let Some(content) = artifact {
                let content: Value =
                    serde_json::from_str(&content).map_err(|e| invalid(e.to_string()))?;
                let artifact = json!({"execution_id":request["execution_id"],"artifact_type":"account_snapshot_before","content":content});
                detail["before_account_assets"] = summary_refs::resolve_artifact_content(
                    connection,
                    &artifact,
                    Some(integer(request, "account_id")?),
                )?["account_assets"]
                    .clone();
            } else if let Some(input) = record["input_id"].as_str() {
                let observations =
                    crate::asset_ops::read_input_asset_observations(connection, input)?;
                if let Some(before) = observations
                    .as_array()
                    .into_iter()
                    .flatten()
                    .find(|row| row["path"] == "/before_account_assets")
                {
                    detail["before_account_assets"] = before["account_assets"].clone();
                }
            }
            detail["view"] = crate::execution_view::build(
                &detail["result"],
                &detail["before_account_assets"],
                crate::execution_view::OrderPrices::Confirmed,
            );
            Ok(detail)
        }
        "status" => persisted_status(connection, request),
        "target_sizing" => target_sizing_on(
            connection,
            text(request, "execution_id")?,
            match request.get("account_id") {
                None | Some(Value::Null) => None,
                Some(_) => Some(integer(request, "account_id")?),
            },
        ),
        "last_target" => last_target(connection, request),
        _ => Err(invalid("未知执行读取阶段")),
    }
}

pub fn execution_read(path: &str, request: &Value) -> Result<Value, AnalysisError> {
    let mut connection = storage_connection::open_reader(Path::new(path))?;
    let transaction = connection.transaction().map_err(sql)?;
    read_on(&transaction, request)
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ExecutionLinks {
    account_id: i64,
    identities: Vec<(String, String)>,
}

/// 一次快照内按账户和完整订单身份查最新执行关联。
pub fn order_execution_links(path: &str, request: &Value) -> Result<Value, AnalysisError> {
    let request: ExecutionLinks = serde_json::from_value(request.clone())
        .map_err(|error| AnalysisError::new("INVALID_REQUEST", error.to_string()))?;
    if request.account_id < 1 {
        return Err(AnalysisError::new(
            "INVALID_REQUEST",
            "account_id 必须为正整数",
        ));
    }
    if request.identities.is_empty() {
        return Ok(json!([]));
    }
    let connection = storage_connection::open_reader(Path::new(path))?;
    let mut statement = connection
        .prepare(
            "WITH wanted(symbol,order_id) AS (
                SELECT json_extract(value,'$[0]'),json_extract(value,'$[1]') FROM json_each(?2)
             ), links(symbol,order_id,execution_id,observed,id) AS (
                SELECT symbol,order_id,execution_id,ts_persisted_us,id FROM execution_event
                WHERE account_id=?1 AND (symbol,order_id) IN wanted
                UNION ALL
                SELECT symbol,order_id,execution_id,occurred_at_us,id FROM order_recovery
                WHERE account_id=?1 AND (symbol,order_id) IN wanted
                UNION ALL
                SELECT r.symbol,json_extract(o.value,'$.order_id'),r.execution_id,r.occurred_at_us,r.id
                FROM order_recovery r JOIN json_each(r.details,'$.orders') o
                WHERE r.account_id=?1 AND r.kind='checkpoint' AND r.order_id IS NULL
                  AND (r.symbol,json_extract(o.value,'$.order_id')) IN wanted
                UNION ALL
                SELECT json_extract(data,'$.symbol'),json_extract(data,'$.order_id'),
                       json_extract(data,'$.execution_id'),occurred_at_us,rowid FROM order_submission
                WHERE account_id=?1 AND json_type(data,'$.execution_id')='text'
                  AND (json_extract(data,'$.symbol'),json_extract(data,'$.order_id')) IN wanted
             ), ranked AS (
                SELECT *,row_number() OVER (PARTITION BY symbol,order_id ORDER BY observed DESC,id DESC) AS rank FROM links
             ) SELECT symbol,order_id,execution_id FROM ranked WHERE rank=1 ORDER BY id DESC",
        )
        .map_err(sql)?;
    let rows = statement
        .query_map(
            params![
                request.account_id,
                serde_json::to_string(&request.identities).expect("identities are serializable")
            ],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            },
        )
        .map_err(sql)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(sql)?;
    Ok(json!(rows))
}
