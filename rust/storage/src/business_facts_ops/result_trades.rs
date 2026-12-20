//! 成交按出现位置保存，金额、单位与手续费均使用原始观察。

use rusqlite::Connection;
use serde_json::{json, Map, Value};

use super::encode::{audit_value, join_pointer, store_columns, valid, Rows};
use super::facts_error;
use super::result_orders::CONVERSION_FIELDS;
use crate::error::AnalysisError;

const TRADE_FIELDS: &[(&str, &str)] = &[
    ("trade_id", "identity"),
    ("symbol", "text"),
    ("order_id", "identity"),
    ("trade_time", "time"),
    ("trade_volume", "number"),
    ("trade_price", "number"),
    ("trade_value", "number"),
    ("extra", "json"),
];

fn conversion_row(record_id: i64, path: &str, value: &Value) -> Result<Map<String, Value>, String> {
    let (columns, evidence) = store_columns(
        value.as_object().unwrap_or(&Map::new()),
        CONVERSION_FIELDS,
        &[],
    )?;
    let Value::Object(mut row) = json!({
        "record_id": record_id, "trade_path": path,
        "state": if value.is_object() { "object" } else { "malformed" },
        "malformed_value": if value.is_object() { Value::Null } else { audit_value(value) },
        "audit_evidence": evidence
    }) else {
        unreachable!("object literal")
    };
    row.extend(columns);
    Ok(row)
}

fn trade_row(
    record_id: i64,
    collection_path: &str,
    ordinal: usize,
    value: &Value,
) -> Result<Map<String, Value>, String> {
    let payload = value.as_object();
    let (mut columns, evidence) = super::encode::store_facts(
        payload.unwrap_or(&Map::new()),
        TRADE_FIELDS,
        &["value_conversion"],
        super::encode::TRADE_FACTS,
    )?;
    // CTP 结算索引沿用柜台方向码。普通成交没有开平标记，不能进入结算匹配。
    if let Some(extra) = columns.get_mut("extra").and_then(Value::as_object_mut) {
        match extra.get("offset_flag").and_then(Value::as_str) {
            Some("") => {
                extra.remove("offset_flag");
            }
            Some(_) => match extra.get("direction").and_then(Value::as_str) {
                Some("BUY") => extra["direction"] = json!("0"),
                Some("SELL") => extra["direction"] = json!("1"),
                _ => {}
            },
            None => {}
        }
    }
    let extra = columns.get("extra").and_then(Value::as_object);
    let commission = extra.and_then(|extra| extra.get("commission"));
    let fee = commission.filter(|value| !value.is_null() && valid(value, "number"));
    let currency = extra
        .and_then(|extra| extra.get("commission_asset"))
        .filter(|value| value.is_string());
    let Value::Object(mut row) = json!({
        "record_id": record_id, "path": join_pointer(collection_path, &ordinal.to_string()),
        "collection_path": collection_path, "ordinal": ordinal,
        "state": if payload.is_some() { "object" } else { "malformed" },
        "malformed_value": if payload.is_some() { Value::Null } else { audit_value(value) },
        "conversion_recorded": payload.is_some_and(|payload| payload.contains_key("value_conversion")),
        "fee": fee, "fee_currency": currency,
        "fee_state": match commission {
            None => "absent", Some(Value::Null) => "null",
            Some(_) if fee.is_some() => "value", _ => "invalid"
        },
        "audit_evidence": evidence
    }) else {
        unreachable!("object literal")
    };
    row.extend(columns);
    for key in ["trade_id", "order_id"] {
        let state = match payload.and_then(|payload| payload.get(key)) {
            None => "absent",
            Some(Value::Null) => "null",
            Some(_) if row[key].is_null() => "invalid",
            _ => "value",
        };
        row.insert(format!("{key}_state"), json!(state));
    }
    Ok(row)
}

fn append_collection(
    collections: &mut Vec<Map<String, Value>>,
    trades: &mut Vec<Map<String, Value>>,
    conversions: &mut Vec<Map<String, Value>>,
    record_id: i64,
    scope: &str,
    ordinal: usize,
    map_key: Option<&str>,
    group: &Map<String, Value>,
) -> Result<(), String> {
    let Some(value) = group.get("trades") else {
        return Ok(());
    };
    let path = join_pointer(scope, "trades");
    let Value::Object(collection) = json!({
        "record_id": record_id, "path": path, "parent_path": scope,
        "ordinal": ordinal, "map_key": map_key,
        "state": if value.is_array() { "array" } else { "malformed" },
        "member_count": value.as_array().map(Vec::len),
        "malformed_value": if value.is_array() { Value::Null } else { audit_value(value) },
        "audit_evidence": {}
    }) else {
        unreachable!("object literal")
    };
    collections.push(collection);
    if let Some(values) = value.as_array() {
        for (index, member) in values.iter().enumerate() {
            let row = trade_row(record_id, &path, index, member)?;
            if let Some(conversion) = member.get("value_conversion") {
                conversions.push(conversion_row(
                    record_id,
                    row["path"].as_str().expect("path"),
                    conversion,
                )?);
            }
            trades.push(row);
        }
    }
    Ok(())
}

/// 纯编码供终态事务与 0037 历史转换共用。
pub(crate) fn encode_trades(
    record_id: i64,
    payload: &Map<String, Value>,
) -> Result<(Rows, Rows, Rows), String> {
    let mut collections = Vec::new();
    let mut trades = Vec::new();
    let mut conversions = Vec::new();
    append_collection(
        &mut collections,
        &mut trades,
        &mut conversions,
        record_id,
        "",
        0,
        None,
        payload,
    )?;
    if let Some(symbols) = payload.get("symbol_results").and_then(Value::as_object) {
        for (ordinal, (key, value)) in symbols.iter().enumerate() {
            if let Some(group) = value.as_object() {
                append_collection(
                    &mut collections,
                    &mut trades,
                    &mut conversions,
                    record_id,
                    &join_pointer("/symbol_results", key),
                    ordinal,
                    Some(key),
                    group,
                )?;
            }
        }
    }
    Ok((collections, trades, conversions))
}

// 已发布的 0034–0050 也由同一套审计解码器读写。
pub(crate) fn table(c: &Connection) -> rusqlite::Result<&'static str> {
    c.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='account_trade')",
        [],
        |r| {
            Ok(if r.get::<_, bool>(0)? {
                "account_trade"
            } else {
                "business_trade"
            })
        },
    )
}

pub(crate) fn key(symbol: &str, id: &Value, extra: &Value) -> Option<String> {
    let text = match id {
        Value::String(v) => v.trim().to_string(),
        Value::Number(v) => v.to_string(),
        _ => return None,
    };
    if symbol.is_empty() || text.is_empty() {
        return None;
    }
    if let (Some(exchange), Some(day)) =
        (extra["exchange_id"].as_str(), extra["trading_day"].as_str())
    {
        if !exchange.is_empty() && !day.is_empty() {
            return Some(crate::analysis::settlement::trade_key(&format!(
                "{exchange}:{day}:{symbol}:{text}"
            )));
        }
    }
    Some(format!("{symbol}:{text}"))
}

// 同一成交先由账户落库时，执行收尾只能补归属、审计路径和缺失字段。
pub(super) const ATTACH_AUDIT: &str = "
    ON CONFLICT(account_id,trade_key) DO UPDATE SET
        record_id=excluded.record_id, path=excluded.path, collection_path=excluded.collection_path,
        ordinal=excluded.ordinal, audit_evidence=excluded.audit_evidence,
        execution_id=coalesce(account_trade.execution_id,excluded.execution_id),
        order_id=coalesce(nullif(nullif(account_trade.order_id,'null'),'\"\"'),excluded.order_id),
        trade_time_us=coalesce(account_trade.trade_time_us,excluded.trade_time_us),
        trade_value=coalesce(account_trade.trade_value,excluded.trade_value),
        fee=coalesce(account_trade.fee,excluded.fee),
        fee_currency=coalesce(account_trade.fee_currency,excluded.fee_currency),
        fee_state=CASE WHEN account_trade.fee IS NOT NULL THEN account_trade.fee_state ELSE excluded.fee_state END,
        extra=json_patch(coalesce(excluded.extra,'{}'),coalesce(account_trade.extra,'{}')),
        conversion_recorded=max(account_trade.conversion_recorded,excluded.conversion_recorded)
    WHERE account_trade.record_id IS NULL AND account_trade.path IS NULL
      AND (account_trade.execution_id IS NULL OR account_trade.execution_id=excluded.execution_id)
      AND account_trade.trade_volume=excluded.trade_volume AND account_trade.trade_price=excluded.trade_price
      AND (account_trade.order_id IS NULL OR account_trade.order_id IN ('null','\"\"') OR account_trade.order_id=excluded.order_id)";

/// 只使用调用方连接，不开启或提交事务。
pub(crate) fn insert_trades(
    connection: &Connection,
    record_id: i64,
    payload: &Map<String, Value>,
) -> Result<(), AnalysisError> {
    let (collections, mut trades, conversions) =
        encode_trades(record_id, payload).map_err(facts_error)?;
    super::insert_rows(
        connection,
        "business_trade_collection",
        &collections,
        &[
            ("record_id", "integer"),
            ("path", "text"),
            ("parent_path", "text"),
            ("ordinal", "integer"),
            ("map_key", "text"),
            ("state", "text"),
            ("member_count", "integer"),
            ("malformed_value", "json"),
            ("audit_evidence", "json"),
        ],
    )?;
    let mut columns = vec![
        ("record_id", "integer"),
        ("path", "text"),
        ("collection_path", "text"),
        ("ordinal", "integer"),
        ("state", "text"),
        ("malformed_value", "json"),
        ("symbol", "text"),
        ("trade_time", "text"),
        ("trade_id", "json"),
        ("order_id", "json"),
        ("trade_volume", "number"),
        ("trade_price", "number"),
        ("trade_value", "number"),
        ("extra", "json"),
        ("trade_id_state", "text"),
        ("order_id_state", "text"),
        ("conversion_recorded", "boolean"),
        ("fee", "number"),
        ("fee_state", "text"),
        ("fee_currency", "text"),
        ("audit_evidence", "json"),
    ];
    if !trades.is_empty() {
        let table = table(connection).map_err(super::sql)?;
        if table == "account_trade" {
            let (account, execution): (i64, Option<String>) = connection
                .query_row(
                    "SELECT account_id,execution_id FROM executerecord WHERE id=?1",
                    [record_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .map_err(super::sql)?;
            columns.extend([
                ("account_id", "integer"),
                ("execution_id", "text"),
                ("trade_key", "text"),
            ]);
            for row in &mut trades {
                let k = key(
                    row["symbol"].as_str().unwrap_or_default(),
                    &row["trade_id"],
                    &row["extra"],
                )
                .unwrap_or_else(|| {
                    format!("unidentified:{record_id}:{}", row["path"].as_str().unwrap())
                });
                row.insert("account_id".into(), json!(account));
                row.insert("execution_id".into(), json!(execution));
                row.insert("trade_key".into(), json!(k));
            }
        }
        super::insert_rows(connection, table, &trades, &columns)?;
    }
    super::insert_rows(
        connection,
        "business_trade_conversion",
        &conversions,
        &[
            ("record_id", "integer"),
            ("trade_path", "text"),
            ("state", "text"),
            ("malformed_value", "json"),
            ("price_currency", "text"),
            ("value_currency", "text"),
            ("rate", "number"),
            ("reference", "json"),
            ("audit_evidence", "json"),
        ],
    )?;
    Ok(())
}

/// 实时回报、首次校准与主动补查共用同一账户成交身份。
pub fn save_account_trades(path: &str, request: &Value) -> Result<Value, AnalysisError> {
    use rusqlite::params;
    let account = request["account_id"]
        .as_i64()
        .ok_or_else(|| facts_error("缺少账户编号"))?;
    let trades = request["trades"]
        .as_array()
        .ok_or_else(|| facts_error("缺少成交明细"))?;
    let c = crate::writer_scope::open_writer(std::path::Path::new(path))?;
    crate::writer_scope::immediate(&c, || {
        let mut count = 0;
        let mut statement=c.prepare_cached("INSERT INTO account_trade(account_id,trade_key,execution_id,symbol,trade_time_us,trade_id,order_id,trade_volume,trade_price,trade_value,extra,fee,fee_currency,fee_state,conversion_recorded)
            VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15)
            ON CONFLICT(account_id,trade_key) DO UPDATE SET
                execution_id=coalesce(account_trade.execution_id,excluded.execution_id),
                fee=coalesce(account_trade.fee,excluded.fee),
                fee_currency=coalesce(account_trade.fee_currency,excluded.fee_currency),
                fee_state=CASE WHEN account_trade.fee IS NULL AND excluded.fee IS NOT NULL THEN 'value' ELSE account_trade.fee_state END,
                extra=CASE WHEN account_trade.fee IS NULL AND excluded.fee IS NOT NULL
                    THEN json_set(coalesce(account_trade.extra,'{}'),'$.commission',excluded.fee,'$.commission_asset',excluded.fee_currency)
                    ELSE account_trade.extra END
            WHERE ((account_trade.execution_id IS NULL AND excluded.execution_id IS NOT NULL AND account_trade.record_id IS NULL)
                   OR (account_trade.fee IS NULL AND excluded.fee IS NOT NULL))
              AND account_trade.trade_price=excluded.trade_price AND account_trade.trade_volume=excluded.trade_volume
              AND (account_trade.order_id IS NULL OR account_trade.order_id IN ('null','\"\"') OR account_trade.order_id=excluded.order_id)").map_err(super::sql)?;
        for item in trades {
            let t = &item[0];
            let symbol = t["symbol"].as_str().unwrap_or_default();
            let id =
                key(symbol, &t["trade_id"], t).ok_or_else(|| facts_error("柜台成交缺少身份"))?;
            let at = crate::time_us::parse(t["trade_time"].as_str().unwrap_or_default())
                .map_err(facts_error)?;
            let mut row = trade_row(0, "", 0, t).map_err(facts_error)?;
            if !item[2].is_null() {
                row.get_mut("extra").unwrap()["multiplier"] = item[2].clone();
            }
            if !t["value_conversion"].is_null() {
                row.get_mut("extra").unwrap()["conversion"] = t["value_conversion"].clone();
            }
            count += statement
                .execute(params![
                    account,
                    id,
                    item[1].as_str(),
                    symbol,
                    at,
                    t["trade_id"].to_string(),
                    t["order_id"].to_string(),
                    t["trade_volume"].as_f64(),
                    t["trade_price"].as_f64(),
                    t["trade_value"].as_f64(),
                    row["extra"].to_string(),
                    row["fee"].as_f64(),
                    row["fee_currency"].as_str(),
                    row["fee_state"].as_str(),
                    !t["value_conversion"].is_null()
                ])
                .map_err(super::sql)?;
        }
        if count > 0 {
            c.execute("INSERT INTO account_analysis(account_id,source_version,dirty_record) VALUES(?1,1,0)
            ON CONFLICT(account_id) DO UPDATE SET source_version=source_version+1,dirty_record=0,requested=1,failures=0,retry_at_us=0,error=NULL",[account]).map_err(super::sql)?;
        }
        Ok(json!(count))
    })
}
