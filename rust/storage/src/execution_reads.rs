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
    let intent = crate::intents::get_in_connection(connection, id)?;
    let active = intent.as_ref().is_some_and(|value| {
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
        return Ok(intent.map(|value| json!({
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
        if let Some(intent) = intent.filter(|value| {
            value["status"] == "FAILED" && value["error"].as_str().is_some_and(|s| !s.is_empty())
        }) {
            payload["status"] = json!("FAILED");
            payload["error"] = intent["error"].clone();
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

/// 已回放的持仓，加上尚未进入所有回放窗口的目标。
fn replay_reference_symbols(connection: &Connection, account: i64) -> Result<Value, AnalysisError> {
    let mut statement = connection
        .prepare(
            "SELECT symbol FROM analysis_replay_position WHERE account_id=?1
         UNION
         SELECT t.map_key FROM executerecord e
         JOIN execution_input_target t ON t.input_id=e.input_id
         WHERE e.account_id=?1 AND e.result_staged=0 AND t.role='curr_target' AND t.value!=0
           AND e.id>COALESCE((SELECT min(max_id) FROM analysis_state WHERE account_id=?1),0)",
        )
        .map_err(sql)?;
    let symbols = statement
        .query_map([account], |row| row.get::<_, String>(0))
        .map_err(sql)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(sql)?;
    Ok(json!(symbols))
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
    // 阶段首批和全量快照都带 start_volume。从最近的起点按订单号折叠后续变化。
    // 已核对的组只有出现核对后的柜台终态才可能通过末尾的 HAVING。
    let mut statement = connection.prepare(
        "WITH checked AS (
            SELECT execution_id,symbol,max(id) AS id FROM execution_event
            WHERE account_id=?1 AND event_type='ORDER_POSITION_RECONCILED' GROUP BY execution_id,symbol
        ), last_exchange AS (
            SELECT execution_id,symbol,max(id) AS id FROM execution_event
            WHERE account_id=?1 AND event_type='ORDER_TERMINAL'
              AND reason_family='EXCHANGE' AND status='SUCCESS'
              AND json_type(details,'$.order.terminal_status')='text'
            GROUP BY execution_id,symbol
        ), settled AS MATERIALIZED (
            SELECT c.execution_id,c.symbol FROM checked c
            LEFT JOIN last_exchange t USING(execution_id,symbol)
            WHERE t.id IS NULL OR t.id<=c.id
        ), checkpoints AS (
            SELECT id,execution_id,symbol,json_extract(details,'$.start_volume') AS start_volume,
                   row_number() OVER (PARTITION BY execution_id,symbol ORDER BY id DESC) AS rank
            FROM execution_event WHERE account_id=?1 AND event_type='POSITION_CHECKPOINT'
              AND json_type(details,'$.start_volume') IN ('integer','real')
              AND NOT EXISTS (SELECT 1 FROM settled z
                              WHERE z.execution_id=execution_event.execution_id AND z.symbol=execution_event.symbol)
        ), changes AS (
            SELECT e.execution_id,e.algorithm,e.symbol,json_extract(o.value,'$.order_id') AS order_id,
                   s.start_volume,o.value AS body,json_type(e.details,'$.expected_volume') IS NULL AS delta,
                   row_number() OVER (PARTITION BY e.execution_id,e.symbol,json_extract(o.value,'$.order_id')
                                      ORDER BY e.id DESC) AS rank
            FROM checkpoints s JOIN execution_event e ON e.execution_id=s.execution_id AND e.symbol=s.symbol
            JOIN json_each(e.details,'$.orders') o
            WHERE s.rank=1 AND e.id>=s.id AND e.account_id=?1 AND e.event_type='POSITION_CHECKPOINT'
        ), current_orders AS (
            SELECT *,json_extract(body,'$.status') IN ('已成交','已撤销','已拒绝','已过期') AS terminal
            FROM changes WHERE rank=1
        ), recorded AS (
            SELECT r.execution_id,s.map_key AS symbol,json_extract(o.order_id,'$') AS order_id,
                   COALESCE(s.algorithm,'SINGLE-MAKER') AS algorithm,o.filled_volume,
                   o.status IN ('已成交','已撤销','已拒绝','已过期') AS terminal,
                   json_extract(o.extra,'$.terminal_confirmation_pending') AS pending
            FROM executerecord r JOIN execution_symbol_result s ON s.record_id=r.id
            JOIN execution_order o ON o.record_id=r.id AND o.path=s.path || '/orders'
            WHERE r.account_id=?1 AND o.kind='object'
              AND NOT EXISTS (SELECT 1 FROM settled z WHERE z.execution_id=r.execution_id AND z.symbol=s.map_key)
        ), exchange AS (
            SELECT id,execution_id,symbol,order_id,json_extract(details,'$.order') AS body,
                   json_extract(details,'$.order.filled_volume') AS filled,
                   row_number() OVER (PARTITION BY execution_id,symbol,order_id
                       ORDER BY json_extract(details,'$.order.filled_volume') DESC,id) AS rank
            FROM execution_event WHERE account_id=?1 AND event_type='ORDER_TERMINAL'
              AND reason_family='EXCHANGE' AND status='SUCCESS'
              AND json_type(details,'$.order.terminal_status')='text'
              AND NOT EXISTS (SELECT 1 FROM settled z
                              WHERE z.execution_id=execution_event.execution_id AND z.symbol=execution_event.symbol)
        ), candidates AS (
            SELECT execution_id,symbol,order_id,algorithm FROM current_orders
            UNION
            SELECT r.execution_id,r.symbol,r.order_id,r.algorithm FROM recorded r
            WHERE (r.pending=1 AND NOT r.terminal) OR EXISTS (
                SELECT 1 FROM exchange t WHERE t.rank=1 AND t.execution_id=r.execution_id
                  AND t.symbol=r.symbol AND t.order_id=r.order_id AND t.filled>r.filled_volume
            )
            UNION
            SELECT p.execution_id,p.symbol,p.order_id,p.algorithm FROM execution_event p
            WHERE p.account_id=?1 AND p.event_type='ORDER_TERMINAL_PENDING'
              AND NOT EXISTS (SELECT 1 FROM settled z WHERE z.execution_id=p.execution_id AND z.symbol=p.symbol)
              AND NOT EXISTS (
                  SELECT 1 FROM execution_event e JOIN json_each(e.details,'$.orders') o
                  WHERE e.account_id=?1 AND e.execution_id=p.execution_id AND e.symbol=p.symbol
                    AND e.event_type='POSITION_CHECKPOINT' AND json_extract(o.value,'$.order_id')=p.order_id
              )
        ), evidence AS (
            SELECT p.*,COALESCE(t.body,CASE WHEN o.terminal THEN
                       json_set(o.body,'$.terminal_status',json_extract(o.body,'$.status')) END) AS terminal_body,
                   c.id AS checked_id,t.id AS terminal_id,t.filled AS exchange_fill,
                   max(COALESCE(json_extract(o.body,'$.filled_volume'),0),COALESCE(r.filled_volume,0)) AS known_fill,
                   (NOT COALESCE(r.terminal,0) AND (o.order_id IS NULL OR NOT o.terminal
                      OR (o.delta AND json_extract(o.body,'$.filled_volume')<>0))) AS pending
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

fn read_on(connection: &Connection, request: &Value) -> Result<Value, AnalysisError> {
    match text(request, "op")? {
        "pending_positions" => {
            // 新字段由既有审计证据无损保存；每个品种只采用最近一次持仓核对结论。
            let mut statement = connection.prepare(
                "WITH evidence AS (
                    SELECT s.map_key AS symbol,
                           json_extract(s.audit_evidence,'$.unrecognized_fields.expected_volume') AS expected,
                           json_extract(s.audit_evidence,'$.unrecognized_fields.position_confirmed') AS confirmed,
                           r.created_at_us AS observed_at,r.id AS record_id
                    FROM executerecord r JOIN execution_symbol_result s ON s.record_id=r.id
                    WHERE r.account_id=?1 AND s.node_kind='object'
                      AND json_type(s.audit_evidence,'$.unrecognized_fields.expected_volume') IN ('integer','real')
                    UNION ALL
                    SELECT p.key,p.value,0,a.created_at_us,0
                    FROM execution_intent i JOIN execution_artifact a ON a.execution_id=i.execution_id
                    JOIN json_each(a.content,'$.positions') p
                    WHERE i.account_id=?1 AND a.artifact_type='POSITION_CONFIRMATION'
                      AND p.type IN ('integer','real')
                    UNION ALL
                    SELECT symbol,json_extract(details,'$.expected_volume'),0,ts_persisted_us,0
                    FROM execution_event WHERE account_id=?1
                      AND event_type IN ('POSITION_CHECKPOINT','ORDER_POSITION_RECONCILED')
                      AND json_type(details,'$.expected_volume') IN ('integer','real')
                ), latest AS (
                    SELECT *,row_number() OVER (
                        PARTITION BY symbol ORDER BY observed_at DESC,record_id DESC
                    ) AS rank FROM evidence
                ) SELECT symbol,expected FROM latest WHERE rank=1 AND confirmed=0"
            ).map_err(sql)?;
            let rows = statement
                .query_map([integer(request, "account_id")?], |row| {
                    Ok((row.get::<_, String>(0)?, json!(row.get::<_, f64>(1)?)))
                })
                .map_err(sql)?
                .collect::<Result<Map<_, _>, _>>()
                .map_err(sql)?;
            Ok(Value::Object(rows))
        }
        "pending_order_terminals" => {
            pending_order_terminals(connection, integer(request, "account_id")?)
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
            }
            detail["view"] =
                crate::execution_view::build(&detail["result"], &detail["before_account_assets"]);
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
        "replay_reference_symbols" => {
            replay_reference_symbols(connection, integer(request, "account_id")?)
        }
        _ => Err(invalid("未知执行读取阶段")),
    }
}

pub fn execution_read(path: &str, request: &Value) -> Result<Value, AnalysisError> {
    let mut connection = storage_connection::open_reader(Path::new(path))?;
    if request["op"] == "replay_reference_symbols" {
        // Optional settlement evidence must not queue behind a database writer.
        let timeout: i64 = connection
            .pragma_query_value(None, "busy_timeout", |row| row.get(0))
            .map_err(sql)?;
        connection
            .busy_timeout(std::time::Duration::ZERO)
            .map_err(sql)?;
        let result = read_on(&connection, request);
        connection
            .busy_timeout(std::time::Duration::from_millis(timeout as u64))
            .map_err(sql)?;
        return result;
    }
    let transaction = connection.transaction().map_err(sql)?;
    read_on(&transaction, request)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replay_reference_symbols_include_replay_positions_and_pending_targets() {
        let connection = Connection::open_in_memory().unwrap();
        connection.execute_batch(
            "CREATE TABLE analysis_state(account_id INTEGER, max_id INTEGER);
             CREATE TABLE analysis_replay_position(account_id INTEGER, symbol TEXT);
             CREATE TABLE executerecord(id INTEGER, account_id INTEGER, input_id TEXT, result_staged INTEGER);
             CREATE TABLE execution_input_target(input_id TEXT, role TEXT, map_key TEXT, value REAL);
             INSERT INTO analysis_state VALUES(1,4);
             INSERT INTO analysis_replay_position VALUES(1,'m2701'),(2,'other_replay');
             INSERT INTO executerecord VALUES(3,1,'old',0),(5,1,'new',0),(6,1,'staged',1),(7,2,'other',0);
             INSERT INTO execution_input_target VALUES
                ('old','curr_target','archived',1),('new','curr_target','c2701',2),
                ('new','curr_target','zero',0),('staged','curr_target','staged',1),
                ('other','curr_target','other',1);",
        ).unwrap();
        assert_eq!(
            replay_reference_symbols(&connection, 1).unwrap(),
            json!(["c2701", "m2701"])
        );
    }

    fn fixture() -> Connection {
        let connection = Connection::open_in_memory().unwrap();
        connection.execute_batch("CREATE TABLE executerecord(id INTEGER PRIMARY KEY,
            account_id INTEGER,is_success INTEGER,input_id TEXT,execution_id TEXT,created_at_us INTEGER,result_staged INTEGER DEFAULT 0);
            CREATE TABLE execution_input(id TEXT,curr_target_state TEXT,curr_target_count INTEGER,
              sizing_context_state TEXT,long_leverage REAL,short_leverage REAL,weight_precision REAL);
            CREATE TABLE execution_input_target(input_id TEXT,role TEXT,map_key TEXT,value REAL);").unwrap();
        connection.execute_batch("CREATE TABLE execution_intent(execution_id TEXT,account_id INTEGER,kind TEXT,trigger_source TEXT,status TEXT,channel TEXT,algorithm TEXT,payload TEXT,created_at_us INTEGER,started_at_us INTEGER,finished_at_us INTEGER,error TEXT,cancel_requested_at_us INTEGER,cancel_reason TEXT,terminate_mode TEXT);").unwrap();
        connection
    }

    #[test]
    fn settled_order_history_is_pruned_and_late_fill_still_reopens() {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };

        let connection = fixture();
        connection.execute_batch(r#"
            CREATE TABLE execution_symbol_result(record_id INTEGER,path TEXT,map_key TEXT,algorithm TEXT,audit_evidence TEXT);
            CREATE TABLE execution_order(record_id INTEGER,path TEXT,kind TEXT,order_id TEXT,symbol TEXT,
                direction TEXT,order_type TEXT,price REAL,volume REAL,filled_volume REAL,status TEXT,extra TEXT);
            CREATE TABLE business_trade(record_id INTEGER,collection_path TEXT,order_id TEXT,trade_volume REAL);
            CREATE TABLE execution_event(
                id INTEGER PRIMARY KEY,account_id INTEGER,execution_id TEXT,symbol TEXT,
                algorithm TEXT,order_id TEXT,event_type TEXT,reason_family TEXT,status TEXT,details TEXT
            );
            CREATE INDEX event_by_account ON execution_event(account_id,id);
            CREATE INDEX event_by_type ON execution_event(event_type,id);
            WITH RECURSIVE history(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM history WHERE n<1000),
            evidence(ordinal,kind,body) AS (VALUES
                (1,'POSITION_CHECKPOINT','{"start_volume":0,"expected_volume":1,"orders":[{"order_id":"o","status":"已成交","filled_volume":1}]}'),
                (2,'ORDER_TERMINAL','{"order":{"terminal_status":"已成交","filled_volume":1}}'),
                (3,'ORDER_POSITION_RECONCILED','{"expected_volume":1}')
            )
            INSERT INTO execution_event SELECT 3*n+ordinal,1,'closed'||n,'rb','SINGLE-MAKER','o',kind,'EXCHANGE','SUCCESS',body
            FROM history CROSS JOIN evidence;
            INSERT INTO execution_event VALUES
                (4001,1,'late','rb','SINGLE-MAKER','o','POSITION_CHECKPOINT','EXCHANGE','SUCCESS',
                    '{"start_volume":0,"expected_volume":0,"orders":[{"order_id":"o","status":"已撤销","filled_volume":0}]}'),
                (4002,1,'late','rb','SINGLE-MAKER','o','ORDER_POSITION_RECONCILED','EXCHANGE','SUCCESS','{"expected_volume":0}'),
                (4003,1,'late','rb','SINGLE-MAKER','o','ORDER_TERMINAL','EXCHANGE','SUCCESS',
                    '{"order":{"terminal_status":"已成交","filled_volume":1}}');
        "#).unwrap();
        let steps = Arc::new(AtomicUsize::new(0));
        let budget = Arc::clone(&steps);
        connection.progress_handler(
            100,
            Some(move || budget.fetch_add(100, Ordering::Relaxed) >= 1_000_000),
        );
        let groups = pending_order_terminals(&connection, 1).unwrap();
        assert_eq!(groups.as_array().unwrap().len(), 1);
        assert_eq!(groups[0]["execution_id"], "late");
        assert_eq!(groups[0]["pending"]["o"]["filled_volume"], 1);
        assert!(steps.load(Ordering::Relaxed) < 1_000_000);
    }

    #[test]
    fn status_preserves_active_intent_and_later_partial_failure_priority() {
        let connection = fixture();
        for name in [
            "task_status",
            "execution_id",
            "execution_kind",
            "display_status",
            "display_error",
            "display_outcome",
            "display_outcome_reason",
            "termination_finished_at",
            "termination_requested_at",
            "termination_reason",
            "termination_mode",
        ] {
            if !["execution_id"].contains(&name) {
                let declaration = match name {
                    "termination_finished_at" | "termination_requested_at" => {
                        format!("{name}_us INTEGER")
                    }
                    _ => format!("{name} TEXT"),
                };
                connection
                    .execute_batch(&format!(
                        "ALTER TABLE executerecord ADD COLUMN {declaration};"
                    ))
                    .unwrap();
            }
        }
        connection.execute_batch("INSERT INTO executerecord(id,account_id,is_success,created_at_us,task_status,execution_id,display_status,display_error,termination_mode) VALUES(7,1,0,1767229200123456,'PARTIAL','status','PARTIAL','partial evidence','graceful');").unwrap();
        connection.execute_batch("CREATE TABLE execution_symbol_result(record_id INTEGER,path TEXT,map_key TEXT,node_kind TEXT,status TEXT,outcome TEXT,ordinal INTEGER);").unwrap();
        let request = json!({"execution_id":"status"});
        assert_eq!(
            persisted_status(&connection, &request).unwrap()["status"],
            "PARTIAL"
        );
        connection.execute_batch("INSERT INTO execution_intent(execution_id,account_id,kind,trigger_source,status,channel,algorithm,payload,created_at_us) VALUES('status',1,'rebalance','manual','QUEUED','ctp','SINGLE-MAKER','{}',1767229200123456);").unwrap();
        let queued = persisted_status(&connection, &request).unwrap();
        assert_eq!(queued["status"], "QUEUED");
        assert!(queued["record_id"].is_null());
        connection
            .execute_batch("UPDATE execution_intent SET status='FAILED',error='later failure';")
            .unwrap();
        let failed = persisted_status(&connection, &request).unwrap();
        assert_eq!(failed["status"], "FAILED");
        assert_eq!(failed["error"], "later failure");
        assert_eq!(failed["output_status"], "FAILED");
        assert_eq!(failed["record_id"], 7);
        assert_eq!(failed["terminate_mode"], "graceful");
        connection
            .execute_batch(
                "UPDATE executerecord SET task_status='TERMINATED',termination_finished_at_us=NULL;",
            )
            .unwrap();
        let row = record_on(&connection, "status", None).unwrap().unwrap();
        let receipt = record_status(&connection, &row).unwrap();
        assert!(receipt["finished_at"].is_null());
        assert_eq!(receipt["error"], "partial evidence");
        let persisted = persisted_status(&connection, &request).unwrap();
        assert_eq!(persisted["finished_at"], "2026-01-01T01:00:00.123456Z");
        assert!(persisted["error"].is_null());
    }

    #[test]
    fn targeted_input_reads_preserve_null_and_reject_missing_members() {
        let connection = fixture();
        connection
            .execute(
                "INSERT INTO execution_input VALUES('i','null',NULL,'value',2,NULL,0.01)",
                [],
            )
            .unwrap();
        assert_eq!(
            input_target(&connection, "i").unwrap(),
            json!({"present":true,"target":null})
        );
        assert_eq!(
            sizing_context(&connection, "i").unwrap(),
            json!({"long_leverage":2.0,"weight_precision":0.01})
        );
        connection
            .execute(
                "UPDATE execution_input SET curr_target_state='value',curr_target_count=1",
                [],
            )
            .unwrap();
        assert!(input_target(&connection, "i").is_err());
        connection
            .execute(
                "INSERT INTO execution_input_target VALUES('i','curr_target','short',-0.5)",
                [],
            )
            .unwrap();
        assert_eq!(
            input_target(&connection, "i").unwrap(),
            json!({"present":true,"target":{"short":-0.5}})
        );
    }

    #[test]
    fn latest_success_without_input_does_not_search_older_input() {
        let connection = fixture();
        connection.execute("INSERT INTO executerecord(id,account_id,is_success,input_id,created_at_us) VALUES(1,1,1,'missing-input',1767229200123456)", []).unwrap();
        connection
            .execute(
                "INSERT INTO executerecord(id,account_id,is_success,created_at_us) VALUES(2,1,1,1767229200123456)",
                [],
            )
            .unwrap();
        connection.execute("INSERT INTO executerecord(id,account_id,is_success,input_id,created_at_us) VALUES(3,1,0,'missing-input',1767229200123456)", []).unwrap();
        assert_eq!(
            last_target(&connection, &json!({"account_id":1})).unwrap(),
            json!({"present":false,"target":null})
        );
        assert_eq!(
            last_target(&connection, &json!({"account_id":2})).unwrap(),
            json!({"present":false,"target":null})
        );
    }

    #[test]
    fn missing_execution_status_and_invalid_identifier_are_bounded() {
        let connection = fixture();
        assert_eq!(
            read_on(
                &connection,
                &json!({"op":"status","execution_id":"missing"})
            )
            .unwrap(),
            Value::Null
        );
        assert!(read_on(&connection, &json!({"op":"last_target","account_id":true})).is_err());
    }
}
