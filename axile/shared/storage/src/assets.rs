//! Account asset history; the caller supplies one Store read snapshot.

use std::collections::HashMap;

use rusqlite::{params, types::ValueRef, Connection, Row};
use serde_json::{json, Map, Value};

const ASSET_FIELDS: &[&str] = &[
    "available_cash",
    "total_asset",
    "market_value",
    "currency",
    "update_time",
    "source",
    "extra",
];
const POSITION_FIELDS: &[&str] = &[
    "symbol",
    "volume",
    "available_volume",
    "market_value",
    "direction",
    "avg_price",
    "extra",
];
// 旧表的扩展列存储已命名的快照字段。读写边界拆装，旧凭据字段只用于历史数据往返。
pub(crate) const FUND_FACTS: &[&str] = &[
    "raw",
    "broker_type",
    "trading_day",
    "commission",
    "commission_currency",
    "closed_position_fees",
    "cash_balance",
    "unconverted_cash",
    "asset_indices",
    "index_generation",
    "positions_known",
    "contract_state",
    "stock_depth",
];
pub(crate) const POSITION_FACTS: &[&str] = &[
    "raw",
    "today_volume",
    "stock_unlocks",
    "isolated",
    "position_cost",
    "position_profit",
    "previous_settlement_price",
    "frozen",
    "volume_multiple",
    "last_price",
    "trading_day",
    "exchange_id",
    "native_symbol",
    "quote_asset",
    "fee_rows",
    "combination_origin",
    "valuation_reason",
    "valuation_source",
    "valuation_reference",
    "quote_trading_day",
    "quote_timestamp",
    "quote_update_time",
];
const FILTER: &str = "s.account_id=?1 AND EXISTS (SELECT 1 FROM business_asset_snapshot a
    WHERE a.asset_id=s.asset_fact_id AND a.observation_valid IS TRUE)";

// Shared by history and dashboard; every matching execution owner must validate.
pub(crate) const OWNER_VALID: &str = "CASE WHEN a.account_snapshot_id IS NOT NULL THEN a.account_snapshot_id IS s.id
        ELSE EXISTS (
            SELECT 1 FROM business_asset_binding b JOIN executerecord r ON r.id=b.record_id
            WHERE b.asset_id=a.asset_id AND b.path='/account_assets'
            AND r.account_id IS s.account_id AND r.execution_id IS s.execution_id)
        AND NOT EXISTS (
            SELECT 1 FROM business_asset_binding b JOIN executerecord r ON r.id=b.record_id
            LEFT JOIN execution_input i ON i.id=a.input_id
            WHERE b.asset_id=a.asset_id AND b.path='/account_assets'
            AND r.account_id IS s.account_id AND r.execution_id IS s.execution_id
            AND (CASE WHEN a.record_id IS NOT NULL THEN a.record_id IS r.id
                ELSE i.id IS NOT NULL AND (a.input_id IS r.input_id OR a.input_id IS r.result_input_id)
                AND i.account_id IS r.account_id
                AND coalesce(i.owner_execution_id,i.execution_id) IS r.execution_id
                AND (i.execution_id IS NULL OR i.execution_id IS r.execution_id)
                AND a.path='/after_account_assets' AND a.scope='after_pending' END) IS NOT TRUE)
        END";

fn database(error: rusqlite::Error) -> String {
    format!("ASSET_READ_ERROR: {error}")
}

fn invalid(message: &str) -> String {
    format!("INVALID_DATA: {message}")
}

fn cell(row: &Row<'_>, name: &str) -> Result<Value, String> {
    if name == "update_time" && row.as_ref().column_index("update_time_us").is_ok() {
        return crate::time_us::read_optional(row, "update_time_us")
            .map(|v| json!(v))
            .map_err(database);
    }
    if name == "payload_kind" || name == "positions_kind" || name.ends_with("_state") {
        return row
            .get::<_, String>(name)
            .map(Value::String)
            .map_err(database);
    }
    if name == "positions_count" {
        return row
            .get::<_, Option<i64>>(name)
            .map(|value| json!(value))
            .map_err(database);
    }
    let value = match row.get_ref(name).map_err(database)? {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(value) => json!(value),
        ValueRef::Real(value) => serde_json::Number::from_f64(value)
            .map(Value::Number)
            .ok_or_else(|| invalid("nonfinite asset column"))?,
        ValueRef::Text(value) => {
            let text = std::str::from_utf8(value).map_err(|_| invalid("invalid asset text"))?;
            if [
                "payload_value",
                "audit_evidence",
                "positions_value",
                "extra",
            ]
            .contains(&name)
            {
                serde_json::from_str(text).map_err(|error| invalid(&error.to_string()))?
            } else {
                Value::String(text.into())
            }
        }
        ValueRef::Blob(_) => return Err(invalid("unexpected asset blob")),
    };
    if name == "audit_evidence" && !value.is_null() && !value.is_object() {
        return Err(invalid("invalid audit evidence"));
    }
    Ok(value)
}

pub(crate) fn position(row: &Row<'_>) -> Result<Value, String> {
    position_value(|name| cell(row, name))
}

pub(crate) fn observation(row: &Row<'_>, positions: &[(i64, Value)]) -> Result<Value, String> {
    if row.get::<_, String>("payload_kind").map_err(database)? != "object" {
        return Err(invalid("account asset observation is not an object"));
    }
    observation_with(
        |name| cell(row, name),
        |count| {
            if count != Some(positions.len() as i64) {
                return Err(invalid("incomplete position facts"));
            }
            positions
                .iter()
                .enumerate()
                .map(|(ordinal, (index, item))| {
                    if *index != ordinal as i64 {
                        return Err(invalid("invalid position occurrence sequence"));
                    }
                    Ok(item.clone())
                })
                .collect()
        },
    )
}

fn map_cell(row: &Map<String, Value>, name: &str) -> Result<Value, String> {
    Ok(row.get(name).cloned().unwrap_or(Value::Null))
}

fn columns(
    read: &impl Fn(&str) -> Result<Value, String>,
    fields: &[&str],
) -> Result<Map<String, Value>, String> {
    let mut row = Map::new();
    for &name in fields {
        row.insert(name.into(), read(name)?);
    }
    let evidence = read("audit_evidence")?;
    let evidence = if evidence.is_object() {
        evidence
    } else {
        json!({})
    };
    let mut result = crate::business_detail::columns(&row, fields, &evidence)?;
    let facts = if fields == ASSET_FIELDS {
        FUND_FACTS
    } else {
        POSITION_FACTS
    };
    crate::business_detail::restore_facts(&mut result, facts);
    Ok(result)
}

fn availability(
    view: &mut Map<String, Value>,
    read: &impl Fn(&str) -> Result<Value, String>,
    fields: &[(&str, &str, &str)],
) -> Result<(), String> {
    let mut states = Map::new();
    for &(label, field, column) in fields {
        let state = read(column)?;
        let Some(state) = state.as_str() else {
            return Err(invalid("invalid availability"));
        };
        if !["absent", "null", "value", "invalid"].contains(&state) {
            return Err(invalid("invalid availability"));
        }
        states.insert(label.into(), json!(state));
        if state == "null" {
            view.insert(field.into(), Value::Null);
        }
    }
    view.insert("availability".into(), Value::Object(states));
    Ok(())
}

/// 已解码事实行上的观测还原,供写入端等价比较复用,不必经过 SQL 行。
pub(crate) fn observation_value(
    root: &Map<String, Value>,
    positions: &[Map<String, Value>],
) -> Result<Value, String> {
    observation_with(
        |name| map_cell(root, name),
        |count| {
            if count != Some(positions.len() as i64) {
                return Err(invalid("incomplete position facts"));
            }
            let mut sorted: Vec<_> = positions.iter().collect();
            sorted.sort_by_key(|row| row.get("ordinal").and_then(Value::as_i64).unwrap_or(-1));
            sorted
                .into_iter()
                .enumerate()
                .map(|(ordinal, row)| {
                    if row.get("ordinal").and_then(Value::as_i64) != Some(ordinal as i64) {
                        return Err(invalid("invalid position occurrence sequence"));
                    }
                    position_value(|name| map_cell(row, name))
                })
                .collect()
        },
    )
}

fn observation_with(
    read: impl Fn(&str) -> Result<Value, String>,
    positions: impl FnOnce(Option<i64>) -> Result<Vec<Value>, String>,
) -> Result<Value, String> {
    if read("payload_kind")?.as_str() != Some("object") {
        return read("payload_value");
    }
    let mut view = columns(&read, ASSET_FIELDS)?;
    availability(
        &mut view,
        &read,
        &[
            ("cash", "available_cash", "cash_state"),
            ("equity", "total_asset", "equity_state"),
            ("market_value", "market_value", "market_state"),
        ],
    )?;
    match read("positions_kind")?.as_str() {
        Some("array") => {
            view.insert(
                "positions".into(),
                Value::Array(positions(read("positions_count")?.as_i64())?),
            );
        }
        Some("absent") => {}
        _ => {
            view.insert("positions".into(), read("positions_value")?);
        }
    }
    Ok(Value::Object(view))
}

fn position_value(read: impl Fn(&str) -> Result<Value, String>) -> Result<Value, String> {
    if read("payload_kind")?.as_str() != Some("object") {
        return read("payload_value");
    }
    let mut view = columns(&read, POSITION_FIELDS)?;
    availability(
        &mut view,
        &read,
        &[
            ("volume", "volume", "volume_state"),
            (
                "available_volume",
                "available_volume",
                "available_volume_state",
            ),
            ("market_value", "market_value", "market_value_state"),
            ("avg_price", "avg_price", "avg_price_state"),
        ],
    )?;
    Ok(Value::Object(view))
}

pub(crate) enum Scope {
    All,
    Follow,
    StockSettlement,
    StockDepth,
    ContractSettlement,
}

pub fn page(
    connection: &Connection,
    account_id: i64,
    skip: i64,
    limit: i64,
) -> Result<Value, String> {
    let data = read_page(connection, account_id, skip, limit, Scope::All)?;
    let count: i64 = connection
        .query_row(
            &format!("SELECT count(*) FROM account_asset_snapshot s WHERE {FILTER}"),
            [account_id],
            |row| row.get(0),
        )
        .map_err(database)?;
    Ok(json!({"data":data,"count":count}))
}

pub(crate) fn latest(
    connection: &Connection,
    account_id: i64,
    scope: Scope,
) -> Result<Value, String> {
    Ok(read_page(connection, account_id, 0, 1, scope)?
        .into_iter()
        .next()
        .unwrap_or(Value::Null))
}

// 执行快照和普通资产刷新没有合约的持仓事件游标与盘口消耗记录。
// 只恢复最近一次结算，不能回退到更早的同量仓位。
pub(crate) fn restore_contract(
    connection: &Connection,
    account_id: i64,
    snapshot: &mut Value,
) -> Result<(), String> {
    let current = &snapshot["assets"];
    if snapshot.is_null() || current["contract_state"].is_object() {
        return Ok(());
    }
    let book = latest(connection, account_id, Scope::ContractSettlement)?;
    if book.is_null() {
        return Ok(());
    }
    let positions = current["positions"]
        .as_array()
        .ok_or_else(|| invalid("缺少合约持仓观测"))?;
    let state = &book["assets"]["contract_state"];
    let legs = state["legs"]
        .as_object()
        .ok_or_else(|| invalid("缺少模拟合约账本"))?;
    let mut remaining = legs.iter().collect::<HashMap<_, _>>();
    for row in positions {
        let volume = row["volume"]
            .as_f64()
            .ok_or_else(|| invalid("缺少合约持仓量"))?;
        if volume == 0. {
            continue;
        }
        let symbol = row["symbol"]
            .as_str()
            .ok_or_else(|| invalid("缺少持仓标的"))?;
        let side = match row["direction"].as_str() {
            Some("多头") => "LONG",
            Some("空头") => "SHORT",
            _ => return Err(invalid("缺少持仓方向")),
        };
        let leg = remaining.remove(&format!("{symbol}:{side}"));
        if leg.and_then(|l| l["qty"].as_f64()) != Some(volume) {
            return Err(invalid("合约持仓与最近模拟结算不一致，请核对账户"));
        }
    }
    if !remaining.is_empty() {
        if remaining.len() == legs.len() {
            return Ok(());
        }
        return Err(invalid("合约持仓与最近模拟结算不一致，请核对账户"));
    }
    if current["currency"] != book["assets"]["currency"] {
        return Err(invalid("模拟结算币种不一致"));
    }
    *snapshot = book;
    Ok(())
}

// 旧版执行快照在混仓卖出时会丢失今仓，再次执行还会将其写成 0。
// 每笔模拟成交都先持久化柜台账本。仅在资金和全部持仓仍能核对时恢复该账本，
// 连同原成交时间交给柜台处理跨日，不能把全部冻结量当作今日买入。
pub(crate) fn restore_stock(
    connection: &Connection,
    account_id: i64,
    snapshot: &mut Value,
) -> Result<(), String> {
    let current = &snapshot["assets"];
    if snapshot.is_null() || current["stock_depth"].is_object() {
        return Ok(());
    }
    let Some(rows) = stock_positions(current) else {
        return Ok(());
    };
    // 同一帧可能在重连后再次到达。即使无冻结股或已经卖空，也需核对成交时的已用深度。
    let mut book = latest(connection, account_id, Scope::StockDepth)?;
    if book.is_null() {
        // 旧账本没有盘口标识，沿用原有的冻结批次恢复条件。
        if !rows.values().any(|&(qty, free, _)| free < qty) {
            return Ok(());
        }
        book = latest(connection, account_id, Scope::StockSettlement)?;
    }
    let saved = &book["assets"];
    let Some(positions) = stock_positions(saved) else {
        return Ok(());
    };
    let matches = positions.iter().all(|(symbol, &(qty, free, today))| {
        rows.get(symbol)
            .is_some_and(|&(q, f, t)| qty == q && free == f && (today == t || t == 0.))
    });
    if saved["currency"] == current["currency"]
        && saved["available_cash"].as_f64() == current["available_cash"].as_f64()
        && rows.len() == positions.len()
        && matches
    {
        if positions != rows {
            *snapshot = book;
        } else {
            if let Some(depth) = saved.get("stock_depth") {
                snapshot["assets"]["stock_depth"] = depth.clone();
            }
            // 执行和手工刷新只携带可卖数量。恢复本地账本的待解锁批次，保留最新估值。
            let unlocks: HashMap<_, _> = saved["positions"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|p| Some((p["symbol"].as_str()?, p.get("stock_unlocks")?)))
                .collect();
            for p in snapshot["assets"]["positions"]
                .as_array_mut()
                .into_iter()
                .flatten()
            {
                if let Some(batch) = p["symbol"].as_str().and_then(|s| unlocks.get(s)) {
                    p["stock_unlocks"] = (*batch).clone();
                }
            }
        }
    }
    Ok(())
}

fn stock_positions(assets: &Value) -> Option<HashMap<&str, (f64, f64, f64)>> {
    let mut quantities = HashMap::new();
    for p in assets["positions"].as_array()? {
        let qty = p["volume"].as_f64()?;
        let free = p["available_volume"].as_f64()?;
        let today = p["today_volume"].as_f64().unwrap_or_default();
        if p["direction"] != "多头" || free < 0. || today < 0. || free + today > qty {
            return None;
        }
        if quantities
            .insert(p["symbol"].as_str()?, (qty, free, today))
            .is_some()
        {
            return None;
        }
    }
    Some(quantities)
}

fn read_page(
    connection: &Connection,
    account_id: i64,
    skip: i64,
    limit: i64,
    scope: Scope,
) -> Result<Vec<Value>, String> {
    if skip < 0 || !(1..=500).contains(&limit) {
        return Err(
            "INVALID_REQUEST: skip must be nonnegative and limit must be 1 through 500".into(),
        );
    }
    let exists: bool = connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM account WHERE id=?1)",
            [account_id],
            |row| row.get(0),
        )
        .map_err(database)?;
    if !exists {
        return Err("ACCOUNT_NOT_FOUND: account does not exist".into());
    }
    // 暂停跟随期间的手工观测不能覆盖上次模拟的持仓成本和事件游标。
    let source = match scope {
        Scope::All => "",
        Scope::Follow | Scope::StockSettlement | Scope::StockDepth | Scope::ContractSettlement => "AND EXISTS (SELECT 1 FROM business_asset_snapshot a WHERE a.asset_id=s.asset_fact_id AND a.source='signal_follow')",
    };
    let settlement = match scope {
        Scope::StockSettlement => {
            "AND s.source='manual' AND EXISTS (
            SELECT 1 FROM business_asset_position p WHERE p.asset_id=s.asset_fact_id
              AND json_type(p.extra,'$.stock_unlocks')='object')"
        }
        Scope::StockDepth => {
            "AND s.source='manual' AND EXISTS (
           SELECT 1 FROM business_asset_snapshot a WHERE a.asset_id=s.asset_fact_id
             AND a.observation_valid=1 AND json_type(a.extra,'$.stock_depth')='object')"
        }
        Scope::ContractSettlement => {
            "AND s.source='manual' AND EXISTS (
           SELECT 1 FROM business_asset_snapshot a WHERE a.asset_id=s.asset_fact_id
             AND a.observation_valid=1 AND json_type(a.extra,'$.contract_state')='object')"
        }
        _ => "",
    };
    let page_sql = format!(
        "SELECT s.* FROM account_asset_snapshot s WHERE {FILTER} {source} {settlement}
        ORDER BY s.id DESC LIMIT ?3 OFFSET ?2"
    );
    // Every matching record must validate, not just one favorable owner.
    let sql = format!(
        "WITH page AS ({page_sql})
        SELECT a.*,s.id AS snapshot_id,s.account_id AS snapshot_account_id,
        s.source AS snapshot_source,s.execution_id AS snapshot_execution_id,s.created_at_us,
        {OWNER_VALID} AS owner_valid
        FROM page s JOIN business_asset_snapshot a ON a.asset_id=s.asset_fact_id
        ORDER BY s.id DESC"
    );
    let mut statement = connection.prepare(&sql).map_err(database)?;
    let mut cursor = statement
        .query(params![account_id, skip, limit])
        .map_err(database)?;
    let mut positions: HashMap<String, Vec<(i64, Value)>> = HashMap::new();
    let position_sql = format!(
        "WITH page AS ({page_sql}) SELECT p.* FROM business_asset_position p
         WHERE p.asset_id IN (SELECT asset_fact_id FROM page) ORDER BY p.asset_id,p.ordinal"
    );
    let mut position_statement = connection.prepare(&position_sql).map_err(database)?;
    let mut position_cursor = position_statement
        .query(params![account_id, skip, limit])
        .map_err(database)?;
    while let Some(row) = position_cursor.next().map_err(database)? {
        positions
            .entry(row.get("asset_id").map_err(database)?)
            .or_default()
            .push((row.get("ordinal").map_err(database)?, position(row)?));
    }
    let mut data = Vec::new();
    while let Some(row) = cursor.next().map_err(database)? {
        if !row.get::<_, bool>("owner_valid").map_err(database)? {
            return Err(invalid(
                "asset observation belongs to another snapshot, account or execution",
            ));
        }
        let source: String = row.get("snapshot_source").map_err(database)?;
        if !matches!(source.as_str(), "manual" | "execution") {
            return Err(invalid("invalid snapshot source"));
        }
        let id: String = row.get("asset_id").map_err(database)?;
        let assets = observation(row, positions.get(&id).map(Vec::as_slice).unwrap_or(&[]))?;
        data.push(
            json!({"id":row.get::<_, i64>("snapshot_id").map_err(database)?,
            "account_id":account_id,"assets":assets,"source":source,
            "execution_id":row.get::<_, Option<String>>("snapshot_execution_id").map_err(database)?,
            "created_at":crate::time_us::read(row,"created_at_us").map_err(database)?}),
        );
    }
    Ok(data)
}
