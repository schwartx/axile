//! 资产观测写入及内部读取；终态辅助函数只使用调用方连接。

use std::path::Path;

use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Map, Value};

use crate::business_facts_ops::{encode, facts_error as invalid, insert_rows, sql};
use crate::error::AnalysisError;

fn integer(request: &Value, key: &str) -> Result<i64, AnalysisError> {
    request
        .get(key)
        .and_then(Value::as_i64)
        .ok_or_else(|| invalid(format!("缺少整数参数: {key}")))
}

fn text<'a>(request: &'a Value, key: &str) -> Result<&'a str, AnalysisError> {
    request
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| invalid(format!("缺少字符串参数: {key}")))
}

/// 手工观测头、持仓事实及引用在一个事务内提交。
pub fn asset_snapshot_write(path: &str, request: &Value) -> Result<Value, AnalysisError> {
    let account_id = integer(request, "account_id")?;
    let created_at = text(request, "created_at")?;
    if request.get("account_assets").is_none() {
        return Err(invalid("账户资产观测缺少 account_assets"));
    }
    if request
        .get("result")
        .is_some_and(|result| !result.is_null() && !result.is_object())
    {
        return Err(invalid("资产观测上下文必须是对象"));
    }
    let result = request.get("result").and_then(Value::as_object);
    if !request["account_assets"]
        .as_object()
        .is_some_and(|assets| encode::is_asset_observation(assets, result))
    {
        return Err(invalid("交易接口未返回可信账户资产"));
    }
    let connection = crate::storage_connection::open_writer(Path::new(path), false)?;
    crate::writer_scope::immediate(&connection, || {
        write_manual_snapshot(&connection, account_id, created_at, request)
    })
}

pub(crate) fn write_manual_snapshot(
    connection: &Connection,
    account_id: i64,
    created_at: &str,
    request: &Value,
) -> Result<Value, AnalysisError> {
    let exists: bool = connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM account WHERE id=?1)",
            [account_id],
            |row| row.get(0),
        )
        .map_err(sql)?;
    if !exists {
        return Err(AnalysisError::new("ACCOUNT_NOT_FOUND", "账户不存在"));
    }
    let created_at_us = crate::time_us::parse(created_at).map_err(invalid)?;
    connection
        .execute(
            "INSERT INTO account_asset_snapshot(account_id,source,created_at_us)
             VALUES(?1,'manual',?2)",
            params![account_id, created_at_us],
        )
        .map_err(sql)?;
    let snapshot_id = connection.last_insert_rowid();
    let batch = encode::encode_snapshot_assets(
        snapshot_id,
        request,
        request.get("result").and_then(Value::as_object),
    )
    .map_err(invalid)?;
    write_observation(connection, &batch)?;
    let asset_id = format!("snapshot:{snapshot_id}:/account_assets");
    connection
        .execute(
            "UPDATE account_asset_snapshot SET asset_fact_id=?1 WHERE id=?2",
            params![asset_id, snapshot_id],
        )
        .map_err(sql)?;
    // Snapshot triggers already queue analysis. Backdated observations require replay.
    connection.execute(
        "UPDATE account_analysis SET dirty_record=0 WHERE account_id=?1
         AND ?2 <= (SELECT last_time_us FROM analysis_state WHERE account_id=?1 AND range_key='all')",
        params![account_id,created_at_us],
    ).map_err(sql)?;
    Ok(
        json!({"id": snapshot_id, "account_id": account_id, "asset_fact_id": asset_id,
            "source": "manual", "execution_id": null, "created_at": crate::time_us::format(created_at_us).map_err(invalid)?}),
    )
}

/// 结果中的每次观测保留各自标识；根观测可复用 worker 已提交的事实。
pub(crate) fn encode_result_assets(
    record_id: i64,
    payload: &Value,
    root_asset_id: Option<&str>,
) -> Result<(encode::Rows, encode::Rows, encode::Rows), String> {
    let mut roots = Vec::new();
    let mut positions = Vec::new();
    let mut bindings = Vec::new();
    let mut append =
        |path: String, scope: &str, ordinal: usize, map_key: Option<&str>, value: &Value| {
            let linked = if scope == "after" {
                root_asset_id
            } else {
                None
            };
            let asset_id = linked
                .map(str::to_owned)
                .unwrap_or_else(|| format!("record:{record_id}:{path}"));
            bindings.push(
                json!({"record_id": record_id, "path": path, "asset_id": asset_id,
                "scope": scope, "ordinal": ordinal, "map_key": map_key})
                .as_object()
                .expect("object")
                .clone(),
            );
            if linked.is_none() {
                let mut observation = encode::encode_observation(
                    value,
                    &asset_id,
                    &path,
                    scope,
                    None,
                    if scope == "after" {
                        payload.as_object()
                    } else {
                        None
                    },
                )?;
                observation
                    .root
                    .insert("record_id".into(), json!(record_id));
                observation.root.insert("ordinal".into(), json!(ordinal));
                observation.root.insert("map_key".into(), json!(map_key));
                roots.push(observation.root);
                positions.extend(observation.positions);
            }
            Ok::<(), String>(())
        };
    if let Some(assets) = payload.get("account_assets") {
        append("/account_assets".into(), "after", 0, None, assets)?;
    }
    if let Some(symbols) = payload.get("symbol_results").and_then(Value::as_object) {
        for (ordinal, (key, item)) in symbols.iter().enumerate() {
            if let Some(assets) = item.get("account_assets") {
                append(
                    encode::join_pointer(
                        &encode::join_pointer("/symbol_results", key),
                        "account_assets",
                    ),
                    "symbol",
                    ordinal,
                    Some(key),
                    assets,
                )?;
            }
        }
    }
    Ok((roots, positions, bindings))
}

pub(crate) fn write_result_assets(
    connection: &Connection,
    record_id: i64,
    payload: &Value,
    root_asset_id: Option<&str>,
) -> Result<(), AnalysisError> {
    let (roots, positions, bindings) =
        encode_result_assets(record_id, payload, root_asset_id).map_err(invalid)?;
    for row in &roots {
        insert_asset(connection, row)?;
    }
    insert_positions(connection, &positions)?;
    insert_rows(
        connection,
        "business_asset_binding",
        &bindings,
        &[
            ("record_id", "integer"),
            ("path", "text"),
            ("asset_id", "text"),
            ("scope", "text"),
            ("ordinal", "integer"),
            ("map_key", "text"),
        ],
    )?;

    validate_result_asset_ownership(connection, record_id)
}

pub(crate) fn write_observation(
    connection: &Connection,
    observation: &encode::Observation,
) -> Result<(), AnalysisError> {
    insert_asset(connection, &observation.root)?;
    insert_positions(connection, &observation.positions)
}

pub(crate) fn insert_asset(
    connection: &Connection,
    row: &Map<String, Value>,
) -> Result<(), AnalysisError> {
    insert_rows(
        connection,
        "business_asset_snapshot",
        std::slice::from_ref(row),
        &[
            ("asset_id", "text"),
            ("record_id", "integer"),
            ("input_id", "text"),
            ("account_snapshot_id", "integer"),
            ("path", "text"),
            ("scope", "text"),
            ("ordinal", "integer"),
            ("map_key", "text"),
            ("payload_kind", "text"),
            ("payload_value", "json"),
            ("audit_evidence", "json"),
            ("cash_state", "text"),
            ("equity_state", "text"),
            ("market_state", "text"),
            ("positions_kind", "text"),
            ("positions_count", "integer"),
            ("positions_value", "json"),
            ("observation_valid", "boolean"),
            ("available_cash", "number"),
            ("total_asset", "number"),
            ("market_value", "number"),
            ("currency", "text"),
            ("update_time", "text"),
            ("source", "text"),
            ("extra", "json"),
        ],
    )
}

fn insert_positions(
    connection: &Connection,
    rows: &[Map<String, Value>],
) -> Result<(), AnalysisError> {
    insert_rows(
        connection,
        "business_asset_position",
        rows,
        &[
            ("asset_id", "text"),
            ("ordinal", "integer"),
            ("payload_kind", "text"),
            ("payload_value", "json"),
            ("audit_evidence", "json"),
            ("volume_state", "text"),
            ("available_volume_state", "text"),
            ("market_value_state", "text"),
            ("avg_price_state", "text"),
            ("symbol", "text"),
            ("volume", "number"),
            ("available_volume", "number"),
            ("market_value", "number"),
            ("direction", "text"),
            ("avg_price", "number"),
            ("extra", "json"),
        ],
    )
}

/// 只查询归属标量，供审计在装载大载荷前拒绝越权引用。
pub(crate) fn validate_result_asset_ownership(
    connection: &Connection,
    record_id: i64,
) -> Result<(), AnalysisError> {
    let exists: bool = connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM executerecord WHERE id=?1)",
            [record_id],
            |row| row.get(0),
        )
        .map_err(sql)?;
    if !exists {
        return Err(invalid("资产事实所属执行记录不存在"));
    }
    let error: Option<String> = connection.query_row(
        "SELECT error FROM (SELECT CASE
         WHEN a.asset_id IS NULL THEN '资产绑定缺少观测事实'
         WHEN a.record_id IS NOT NULL AND a.record_id IS NOT r.id THEN '资产观测属于其他执行记录'
         WHEN a.record_id IS NOT NULL AND (b.path IS NOT a.path OR b.scope IS NOT a.scope
             OR b.ordinal IS NOT a.ordinal OR b.map_key IS NOT a.map_key)
             THEN '资产绑定与原始观测发生不一致'
         WHEN a.record_id IS NULL AND (i.id IS NULL
             OR (a.input_id IS NOT r.input_id AND a.input_id IS NOT r.result_input_id))
             THEN '资产观测输入与执行记录不匹配'
         WHEN a.record_id IS NULL AND i.account_id IS NOT r.account_id THEN '资产观测属于其他账户'
         WHEN a.record_id IS NULL AND coalesce(i.owner_execution_id,i.execution_id) IS NOT r.execution_id
             THEN '资产观测属于其他执行'
         WHEN a.record_id IS NULL AND i.execution_id IS NOT NULL AND i.execution_id IS NOT r.execution_id
             THEN '资产观测输入执行标识不匹配'
         WHEN a.record_id IS NULL AND (a.path IS NOT '/after_account_assets' OR a.scope IS NOT 'after_pending'
             OR b.path IS NOT '/account_assets' OR b.scope IS NOT 'after')
             THEN '执行前资产不能绑定为执行后结果' END AS error
         FROM business_asset_binding b JOIN executerecord r ON r.id=b.record_id
         LEFT JOIN business_asset_snapshot a ON a.asset_id=b.asset_id
         LEFT JOIN execution_input i ON i.id=a.input_id WHERE b.record_id=?1)
         WHERE error IS NOT NULL LIMIT 1",
        [record_id], |row| row.get(0),
    ).optional().map_err(sql)?;
    error.map_or(Ok(()), |message| Err(invalid(message)))
}

/// 为已校验归属的结果资产补齐历史索引，与终态事实共用事务。
pub(crate) fn ensure_execution_asset_snapshot(
    connection: &Connection,
    record_id: i64,
) -> Result<(), AnalysisError> {
    let reference = connection
        .query_row(
            "SELECT a.asset_id FROM business_asset_binding b
             JOIN business_asset_snapshot a ON a.asset_id=b.asset_id
             WHERE b.record_id=?1 AND b.path='/account_assets' AND a.observation_valid IS TRUE",
            [record_id],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(sql)?;
    let Some(reference) = reference else {
        return Ok(());
    };
    let typed: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('executerecord') WHERE name='created_at_us')",
        [], |row| row.get(0),
    ).map_err(sql)?;
    // 0033 转换先核对原始证据，之后才统一标量时间。
    let time_column = if typed { "created_at_us" } else { "created_at" };
    let (account_id, execution_id, created_at): (i64, Option<String>, rusqlite::types::Value) =
        connection
            .query_row(
                &format!(
                    "SELECT account_id,execution_id,{time_column} FROM executerecord WHERE id=?1"
                ),
                [record_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .map_err(sql)?;
    let (lookup, identity) = match execution_id.as_deref() {
        Some(execution) => ("execution_id", execution),
        None => ("asset_fact_id", reference.as_str()),
    };
    let mut statement = connection
        .prepare(&format!(
            "SELECT * FROM account_asset_snapshot WHERE {lookup}=?1"
        ))
        .map_err(sql)?;
    let mut cursor = statement.query([identity]).map_err(sql)?;
    if let Some(row) = cursor.next().map_err(sql)? {
        let existing =
            crate::business_detail::decode(row, "account_asset_snapshot").map_err(invalid)?;
        if existing.get("account_id") != Some(&json!(account_id))
            || existing.get("asset_fact_id") != Some(&json!(reference))
            || existing.get("source") != Some(&json!("execution"))
        {
            return Err(invalid("执行资产历史索引与原观测不一致"));
        }
        if cursor.next().map_err(sql)?.is_some() {
            return Err(invalid("执行资产历史索引不唯一"));
        }
        return Ok(());
    }
    connection.execute(
        &format!("INSERT INTO account_asset_snapshot(account_id,asset_fact_id,source,execution_id,{time_column})
         VALUES(?1,?2,'execution',?3,?4)"),
        params![account_id, reference, execution_id, created_at],
    ).map_err(sql)?;
    Ok(())
}

fn observation(connection: &Connection, root: &Map<String, Value>) -> Result<Value, AnalysisError> {
    let positions = crate::business_detail::load(
        connection,
        "business_asset_position",
        "asset_id",
        root.get("asset_id")
            .ok_or_else(|| invalid("资产观测缺少标识"))?,
    )
    .map_err(invalid)?;
    crate::assets::observation_value(root, &positions).map_err(invalid)
}

pub(crate) fn read_input_asset_observations(
    connection: &Connection,
    input_id: &str,
) -> Result<Value, AnalysisError> {
    let mut roots = crate::business_detail::load(
        connection,
        "business_asset_snapshot",
        "input_id",
        &json!(input_id),
    )
    .map_err(invalid)?;
    roots.sort_by(|a, b| {
        a.get("ordinal")
            .and_then(Value::as_i64)
            .cmp(&b.get("ordinal").and_then(Value::as_i64))
            .then_with(|| {
                a.get("path")
                    .and_then(Value::as_str)
                    .cmp(&b.get("path").and_then(Value::as_str))
            })
    });
    roots
        .iter()
        .map(|root| {
            Ok(json!({"asset_id": root.get("asset_id"),
        "path": root.get("path"), "scope": root.get("scope"),
        "observation_valid": root.get("observation_valid"),
        "account_assets": observation(connection,root)?}))
        })
        .collect::<Result<Vec<_>, _>>()
        .map(Value::Array)
}

pub fn asset_snapshot_latest(path: &str, request: &Value) -> Result<Value, AnalysisError> {
    use crate::assets::{latest, restore_stock, Scope};
    let account_id = integer(request, "account_id")?;
    crate::with_read_snapshot(Path::new(path), |connection| {
        let follow = request["follow_only"] == true;
        let mut snapshot = latest(
            connection,
            account_id,
            if follow { Scope::Follow } else { Scope::All },
        )?;
        if follow && request["restore_stock"] == true {
            restore_stock(connection, account_id, &mut snapshot)?;
        } else if follow && request["restore_contract"] == true {
            crate::assets::restore_contract(connection, account_id, &mut snapshot)?;
        }
        if !snapshot.is_null() && request["include_unit_values"] == true {
            // 同一标的最近一次有效市值除以当时数量，得到已含乘数的单位持仓价值。
            let query = format!(
                "SELECT p.symbol,p.market_value/p.volume,MAX(s.id)
                 FROM account_asset_snapshot s
                 JOIN business_asset_snapshot a ON a.asset_id=s.asset_fact_id
                 JOIN business_asset_position p ON p.asset_id=a.asset_id
                 WHERE s.account_id=?1 AND a.observation_valid AND ({})
                   AND p.symbol IS NOT NULL AND p.market_value>0 AND p.volume>0
                 GROUP BY p.symbol",
                crate::assets::OWNER_VALID
            );
            let mut statement = connection.prepare(&query).map_err(sql)?;
            let mut rows = statement.query([account_id]).map_err(sql)?;
            let mut unit_values = Map::new();
            while let Some(row) = rows.next().map_err(sql)? {
                unit_values.insert(
                    row.get(0).map_err(sql)?,
                    json!(row.get::<_, f64>(1).map_err(sql)?),
                );
            }
            snapshot["unit_values"] = Value::Object(unit_values);
        }
        Ok(snapshot)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn count(connection: &Connection, table: &str) -> i64 {
        connection
            .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .unwrap()
    }

    #[test]
    fn latest_trusted_observation_keeps_real_zero_and_null_invalid_states() {
        let connection = crate::migrations::test_database();
        for value in [
            json!({"total_asset":10}),
            json!({"total_asset":0,"available_cash":null,"market_value":"bad"}),
            json!({"total_asset":null}),
            json!({"total_asset":100,"source":"unavailable"}),
        ] {
            write_manual_snapshot(
                &connection,
                1,
                "2026-10-23T09:00:00.000000Z",
                &json!({"account_assets":value}),
            )
            .unwrap();
        }
        let page = crate::assets::page(&connection, 1, 0, 1).unwrap();
        assert_eq!(page["count"], 2);
        let assets = &page["data"][0]["assets"];
        assert_eq!(assets["total_asset"], json!(0.0));
        assert_eq!(assets["available_cash"], Value::Null);
        assert!(assets.get("market_value").is_none());
        assert_eq!(
            assets["availability"],
            json!({"cash":"null","equity":"value","market_value":"invalid"})
        );
    }

    #[test]
    fn wrong_asset_owner_and_before_binding_are_rejected() {
        let db = crate::migrations::test_database();
        let now = "2026-10-23T09:00:00Z";
        crate::business_facts_ops::persist_input(&db, 1, Some("e1"), "i1", &json!({}), now, None)
            .unwrap();
        db.execute_batch(
            "INSERT INTO executerecord(id,account_id,execution_id,input_id,created_at_us,is_success)
             VALUES(17,1,'e1','i1',1792746000000000,1)"
        ).unwrap();
        let payload = json!({"account_assets":{"total_asset":5}});
        let before = encode::encode_input_assets("i1", &payload["account_assets"]).unwrap();
        let after = encode::encode_input_after_assets("i1", payload.as_object().unwrap()).unwrap();
        for (observation, owner, reason) in
            [(before, "e1", "执行前资产"), (after, "e2", "属于其他执行")]
        {
            db.execute("UPDATE executerecord SET execution_id=?1", [owner])
                .unwrap();
            write_observation(&db, &observation).unwrap();
            let asset_id = observation.root["asset_id"].as_str().unwrap();
            let error = crate::writer_scope::immediate(&db, || {
                write_result_assets(&db, 17, &payload, Some(asset_id))
            })
            .unwrap_err();
            assert!(error.error.contains(reason));
            assert_eq!(count(&db, "business_asset_binding"), 0);
        }
    }
}
