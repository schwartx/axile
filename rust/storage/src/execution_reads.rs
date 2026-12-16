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
    day: Option<&str>,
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
              AND (?2 IS NULL OR ctp_recover_order(order_id,?2))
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
              AND (?2 IS NULL OR ctp_recover_order(json_extract(o.value,'$.order_id'),?2))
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
              AND (?2 IS NULL OR ctp_recover_order(json_extract(o.order_id,'$'),?2))
              AND NOT EXISTS (SELECT 1 FROM settled z WHERE z.execution_id=r.execution_id AND z.symbol=s.map_key)
        ), exchange AS (
            SELECT id,execution_id,symbol,order_id,json_extract(details,'$.order') AS body,
                   json_extract(details,'$.order.filled_volume') AS filled,
                   row_number() OVER (PARTITION BY execution_id,symbol,order_id
                       ORDER BY json_extract(details,'$.order.filled_volume') DESC,id) AS rank
            FROM execution_event WHERE account_id=?1 AND event_type='ORDER_TERMINAL'
              AND reason_family='EXCHANGE' AND status='SUCCESS'
              AND (?2 IS NULL OR ctp_recover_order(order_id,?2))
              AND json_type(details,'$.order.terminal_status')='text'
              AND NOT EXISTS (SELECT 1 FROM settled z
                              WHERE z.execution_id=execution_event.execution_id AND z.symbol=execution_event.symbol)
        ), submissions AS (
            SELECT json_extract(data,'$.execution_id') AS execution_id,json_extract(data,'$.symbol') AS symbol,
                   json_extract(data,'$.order_id') AS order_id
            FROM order_submission WHERE account_id=?1 AND json_extract(data,'$.execution_id') IS NOT NULL
              AND (?2 IS NULL OR ctp_recover_order(json_extract(data,'$.order_id'),?2))
              AND coalesce(json_extract(data,'$.operation'),'place_order')='place_order'
              AND json_extract(data,'$.send_status') IN ('accepted','pending','unknown')
              AND coalesce(json_extract(data,'$.broker_status'),'unknown')<>'rejected'
        ), orphan AS (
            SELECT DISTINCT s.* FROM submissions s
            WHERE NOT EXISTS (
                SELECT 1 FROM executerecord r JOIN execution_symbol_result sr ON sr.record_id=r.id
                JOIN execution_order o ON o.record_id=r.id AND o.path=sr.path || '/orders'
                WHERE r.account_id=?1 AND r.execution_id=s.execution_id AND sr.map_key=s.symbol
                  AND json_extract(o.order_id,'$')=s.order_id AND o.status IN ('已成交','已撤销','已拒绝','已过期')
            ) AND NOT EXISTS (
                SELECT 1 FROM execution_event e JOIN json_each(e.details,'$.reviewed_fills') f
                WHERE e.account_id=?1 AND e.execution_id=s.execution_id AND e.symbol=s.symbol
                  AND e.event_type='ORDER_POSITION_RECONCILED' AND f.key=s.order_id
            ) AND NOT EXISTS (
                SELECT 1 FROM current_orders o WHERE o.execution_id=s.execution_id AND o.symbol=s.symbol
                  AND o.order_id=s.order_id
            )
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
              AND (?2 IS NULL OR ctp_recover_order(p.order_id,?2))
              AND NOT EXISTS (SELECT 1 FROM settled z WHERE z.execution_id=p.execution_id AND z.symbol=p.symbol)
              AND NOT EXISTS (
                  SELECT 1 FROM execution_event e JOIN json_each(e.details,'$.orders') o
                  WHERE e.account_id=?1 AND e.execution_id=p.execution_id AND e.symbol=p.symbol
                    AND e.event_type='POSITION_CHECKPOINT' AND json_extract(o.value,'$.order_id')=p.order_id
              )
            UNION
            SELECT execution_id,symbol,order_id,'CTP' FROM orphan
        ), evidence AS (
            SELECT p.*,u.order_id AS orphan_id,COALESCE(t.body,CASE WHEN o.terminal THEN
                       json_set(o.body,'$.terminal_status',json_extract(o.body,'$.status')) END) AS terminal_body,
                   c.id AS checked_id,t.id AS terminal_id,t.filled AS exchange_fill,
                   max(COALESCE(json_extract(o.body,'$.filled_volume'),0),COALESCE(r.filled_volume,0)) AS known_fill,
                   (NOT COALESCE(r.terminal,0) AND (o.order_id IS NULL OR NOT o.terminal
                      OR (o.delta AND json_extract(o.body,'$.filled_volume')<>0))) AS pending
            FROM candidates p
            LEFT JOIN orphan u USING(execution_id,symbol,order_id)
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
        HAVING max(p.orphan_id) IS NOT NULL OR p.checked_id IS NULL OR max(CASE WHEN p.exchange_fill>p.known_fill
                THEN p.terminal_id END)>p.checked_id
        ORDER BY p.execution_id,p.symbol"
    ).map_err(sql)?;
    let rows = statement
        .query_map(params![account_id, day], |row| {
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
        let recorded = recorded_order_position(connection, account_id, &execution, &symbol, day)?;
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
    day: Option<&str>,
) -> Result<Value, AnalysisError> {
    let recorded = connection.query_row(
        "SELECT json_object('start_volume',json_extract(s.audit_evidence,'$.unrecognized_fields.start_volume'),
                    'orders',(SELECT json_group_array(json_object(
                      'order_id',json_extract(o.order_id,'$'),'symbol',o.symbol,'direction',o.direction,
                      'order_type',o.order_type,'price',o.price,'volume',o.volume,'status',o.status,
                      'filled_volume',max(o.filled_volume,COALESCE((SELECT sum(t.trade_volume)
                         FROM business_trade t WHERE t.record_id=r.id AND t.collection_path=s.path || '/trades'
                         AND t.order_id=o.order_id),0))))
                  FROM execution_order o WHERE o.record_id=r.id AND o.path=s.path || '/orders' AND o.kind='object'
                    AND (?4 IS NULL OR ctp_recover_order(json_extract(o.order_id,'$'),?4))))
         FROM executerecord r JOIN execution_symbol_result s ON s.record_id=r.id
         WHERE r.account_id=?1 AND r.execution_id=?2 AND s.map_key=?3
           AND json_type(s.audit_evidence,'$.unrecognized_fields.start_volume') IN ('integer','real')",
        params![account_id, execution, symbol, day], |row| row.get::<_, String>(0),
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
            // 按委托交易日筛选后再取最新结论，避免迟到的历史核对覆盖当日持仓。
            let mut statement = connection.prepare(
                "WITH evidence AS (
                    SELECT s.map_key AS symbol,
                           json_extract(s.audit_evidence,'$.unrecognized_fields.expected_volume') AS expected,
                           json_extract(s.audit_evidence,'$.unrecognized_fields.position_confirmed') AS confirmed,
                           r.created_at_us AS observed_at,r.id AS record_id,r.execution_id,
                           CASE WHEN ?2 IS NOT NULL THEN (
                               SELECT max(ctp_recover_order(json_extract(o.order_id,'$'),?2))
                               FROM execution_order o WHERE o.record_id=r.id AND o.path=s.path || '/orders'
                                 AND o.kind='object'
                           ) END AS order_relevant
                    FROM executerecord r JOIN execution_symbol_result s ON s.record_id=r.id
                    WHERE r.account_id=?1 AND s.node_kind='object'
                      AND json_type(s.audit_evidence,'$.unrecognized_fields.expected_volume') IN ('integer','real')
                    UNION ALL
                    SELECT p.key,p.value,0,a.created_at_us,0,i.execution_id,NULL
                    FROM execution_intent i JOIN execution_artifact a ON a.execution_id=i.execution_id
                    JOIN json_each(a.content,'$.positions') p
                    WHERE i.account_id=?1 AND a.artifact_type='POSITION_CONFIRMATION'
                      AND p.type IN ('integer','real')
                    UNION ALL
                    SELECT symbol,json_extract(details,'$.expected_volume'),0,ts_persisted_us,0,execution_id,
                           CASE WHEN ?2 IS NOT NULL THEN (
                               SELECT max(ctp_recover_order(CASE WHEN event_type='POSITION_CHECKPOINT'
                                   THEN json_extract(o.value,'$.order_id') ELSE o.key END,?2))
                               FROM json_each(details,CASE WHEN event_type='POSITION_CHECKPOINT'
                                   THEN '$.orders' ELSE '$.reviewed_fills' END) o
                           ) END
                    FROM execution_event WHERE account_id=?1
                      AND event_type IN ('POSITION_CHECKPOINT','ORDER_POSITION_RECONCILED')
                      AND json_type(details,'$.expected_volume') IN ('integer','real')
                ), days AS (
                    SELECT json_extract(data,'$.execution_id') AS execution_id,
                           json_extract(data,'$.symbol') AS symbol,
                           max(ctp_recover_order(json_extract(data,'$.order_id'),?2)) AS relevant
                    FROM order_submission WHERE ?2 IS NOT NULL AND account_id=?1
                      AND coalesce(json_extract(data,'$.operation'),'place_order')='place_order'
                    GROUP BY 1,2
                ), latest AS (
                    SELECT *,row_number() OVER (
                        PARTITION BY symbol ORDER BY observed_at DESC,record_id DESC
                    ) AS rank FROM evidence LEFT JOIN days USING(execution_id,symbol)
                    WHERE ?2 IS NULL OR coalesce(order_relevant,relevant,?3 IS NULL OR observed_at>=?3)
                ) SELECT symbol,expected FROM latest WHERE rank=1 AND confirmed=0"
            ).map_err(sql)?;
            let rows = statement
                .query_map(
                    params![
                        integer(request, "account_id")?,
                        request["trading_day"].as_str(),
                        request["session_start_us"].as_i64()
                    ],
                    |row| Ok((row.get::<_, String>(0)?, json!(row.get::<_, f64>(1)?))),
                )
                .map_err(sql)?
                .collect::<Result<Map<_, _>, _>>()
                .map_err(sql)?;
            Ok(Value::Object(rows))
        }
        "pending_order_terminals" => pending_order_terminals(
            connection,
            integer(request, "account_id")?,
            request["trading_day"].as_str(),
        ),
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
    // 只有可识别的旧交易日可以退出恢复。保留缺失或异常的标识供原流程核对。
    if matches!(
        request["op"].as_str(),
        Some("pending_positions" | "pending_order_terminals")
    ) {
        connection
            .create_scalar_function(
                "ctp_recover_order",
                2,
                rusqlite::functions::FunctionFlags::SQLITE_DETERMINISTIC,
                |ctx| {
                    let order = ctx.get_raw(0).as_str().unwrap_or_default();
                    let day = ctx.get_raw(1).as_str().unwrap_or_default();
                    let mut parts = order.split(':');
                    let prefix = parts.next().unwrap_or_default();
                    Ok(prefix >= day
                        || prefix.len() != 8
                        || parts.count() != 3
                        || chrono::NaiveDate::parse_from_str(prefix, "%Y%m%d").is_err())
                },
            )
            .map_err(sql)?;
    }
    let transaction = connection.transaction().map_err(sql)?;
    read_on(&transaction, request)
}
