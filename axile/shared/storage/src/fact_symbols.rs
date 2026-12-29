//! 同一执行的品种展示、计划交易及成交分组所需的仓位。
use crate::{analysis::sql, error::AnalysisError};
use rusqlite::{Connection, Row};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;

pub(crate) type Sizing = BTreeMap<String, (Option<f64>, Option<f64>)>;

pub(crate) struct Detail {
    pub symbols: Vec<Value>,
    pub attempts: Vec<Value>,
    pub sizing: Sizing,
}

const ORDER_COLUMNS: &str = ",
    c.kind, c.item_count,
    (SELECT count(*) FROM execution_order o
        WHERE o.record_id=s.record_id AND o.path=s.path || '/orders') AS actual,
    (SELECT count(*) FROM execution_order o
        WHERE o.record_id=s.record_id AND o.path=s.path || '/orders'
        AND (o.filled_volume IS NULL OR lower(o.direction) NOT IN ('buy','sell') OR o.direction IS NULL)) AS invalid,
    (SELECT coalesce(sum(o.filled_volume*CASE lower(o.direction) WHEN 'buy' THEN 1 ELSE -1 END),0)
        FROM execution_order o WHERE o.record_id=s.record_id AND o.path=s.path || '/orders') AS filled";
const ORDER_JOIN: &str = "LEFT JOIN execution_order_collection c
    ON c.record_id=s.record_id AND c.path=s.path || '/orders'";

fn filled_quantity(row: &Row<'_>, record: i64) -> Result<Option<f64>, AnalysisError> {
    let kind: Option<String> = row.get("kind").map_err(sql)?;
    let expected: Option<i64> = row.get("item_count").map_err(sql)?;
    let actual: i64 = row.get("actual").map_err(sql)?;
    if kind.as_deref() != Some("array") {
        return Ok(None);
    }
    if expected != Some(actual) {
        return Err(AnalysisError::new(
            "SOURCE_FACTS_INCOMPLETE",
            format!("SOURCE_FACTS_INCOMPLETE: record {record}: incomplete orders"),
        ));
    }
    if row.get::<_, i64>("invalid").map_err(sql)? != 0 {
        return Ok(None);
    }
    let value: f64 = row.get("filled").map_err(sql)?;
    Ok(value.is_finite().then_some(value))
}

pub(crate) fn read(
    c: &Connection,
    record: i64,
    include_attempts: bool,
) -> Result<Detail, AnalysisError> {
    let (columns, join) = if include_attempts {
        (ORDER_COLUMNS, ORDER_JOIN)
    } else {
        ("", "")
    };
    let mut query = c.prepare(&format!(
        "SELECT s.map_key,s.node_kind,s.status,s.error,s.outcome,s.outcome_reason,s.reason_code,
            z.current_quantity,z.target_quantity{columns}
         FROM execution_symbol_result s
         LEFT JOIN execution_symbol_sizing z ON z.record_id=s.record_id AND z.path=s.path || '/sizing'
         {join}
         WHERE s.record_id=?1 ORDER BY s.ordinal"
    )).map_err(sql)?;
    let mut rows = query.query([record]).map_err(sql)?;
    let mut symbols = Map::new();
    let mut attempts = Vec::new();
    let mut sizing = Sizing::new();
    // 分页前校验整条记录。尝试保留原行序，展示和仓位沿用按品种取值的规则。
    while let Some(row) = rows.next().map_err(sql)? {
        let symbol: String = row.get("map_key").map_err(sql)?;
        let display = Value::Object(crate::executions::symbol_from_row(row)?);
        let before: Option<f64> = row.get("current_quantity").map_err(sql)?;
        let target: Option<f64> = row.get("target_quantity").map_err(sql)?;
        if include_attempts {
            let planned = target
                .zip(before)
                .map(|(t, b)| t - b)
                .filter(|v| v.is_finite());
            let filled = filled_quantity(row, record)?;
            let reason: String = display["error"]
                .as_str()
                .unwrap_or_default()
                .chars()
                .take(200)
                .collect();
            attempts
                .push(json!({"symbol":symbol,"planned":planned,"filled":filled,"reason":reason}));
        }
        sizing.insert(symbol.clone(), (before, target));
        symbols.insert(symbol, display);
    }
    let symbols = symbols
        .into_iter()
        .map(|(symbol, mut value)| {
            value["symbol"] = json!(symbol);
            value["present"] = json!(31);
            value["memory_message"] = Value::Null;
            value["memory_reason_code"] = Value::Null;
            value
        })
        .collect();
    Ok(Detail {
        symbols,
        attempts,
        sizing,
    })
}
