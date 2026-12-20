//! Frozen execution facts. No model defaults or legacy payload fallback.

use crate::business_facts_ops::encode::{INPUT_FACTS, ORDER_FACTS, TICK_FACTS, TRADE_FACTS};
use rusqlite::{types::ValueRef, Connection, Row};
use serde_json::{json, Map, Value};

// Python's notification hashes include insertion order and its JSON float spelling.
pub(crate) fn wire(value: &serde_json::Value) -> Result<String, String> {
    use serde_json::Value;
    Ok(match value {
        Value::Null => "null".into(),
        Value::Bool(b) => b.to_string(),
        Value::String(s) => serde_json::to_string(s).map_err(invalid)?,
        Value::Number(n) => number_wire(n)?,
        Value::Array(values) => format!(
            "[{}]",
            values
                .iter()
                .map(wire)
                .collect::<Result<Vec<_>, _>>()?
                .join(",")
        ),
        Value::Object(map) => format!(
            "{{{}}}",
            map.iter()
                .map(|(key, value)| Ok(format!(
                    "{}:{}",
                    serde_json::to_string(key).map_err(invalid)?,
                    wire(value)?
                )))
                .collect::<Result<Vec<_>, String>>()?
                .join(",")
        ),
    })
}
fn number_wire(n: &serde_json::Number) -> Result<String, String> {
    let raw = n.to_string();
    let digits = raw.strip_prefix('-').unwrap_or(&raw);
    // 大整数属于冻结证据与哈希，先转 f64 会改变原值。
    if !digits.is_empty() && digits.bytes().all(|value| value.is_ascii_digit()) {
        return Ok(if raw == "-0" { "0".into() } else { raw });
    }
    Ok({
        let f = n
            .as_f64()
            .filter(|value| value.is_finite())
            .ok_or_else(|| invalid("invalid float"))?;
        let raw = serde_json::Number::from_f64(f)
            .ok_or_else(|| invalid("invalid float"))?
            .to_string();
        let negative = raw.starts_with('-');
        let unsigned = raw.trim_start_matches('-');
        let (mantissa, explicit) = if let Some((a, b)) = unsigned.split_once(['e', 'E']) {
            (a, b.parse::<i32>().map_err(invalid)?)
        } else {
            (unsigned, 0)
        };
        let decimal = mantissa.find('.').unwrap_or(mantissa.len()) as i32;
        let digits = mantissa.replace('.', "");
        let first = digits.find(|c| c != '0');
        if let Some(first) = first {
            let exponent = explicit + decimal - first as i32 - 1;
            let significant = digits[first..].trim_end_matches('0');
            let sign = if negative { "-" } else { "" };
            if !(-4..16).contains(&exponent) {
                let mut m = significant[..1].to_string();
                if significant.len() > 1 {
                    m.push('.');
                    m.push_str(&significant[1..]);
                }
                format!(
                    "{sign}{m}e{}{:02}",
                    if exponent < 0 { "-" } else { "+" },
                    exponent.abs()
                )
            } else {
                let point = exponent + 1;
                let mut fixed = if point <= 0 {
                    format!("0.{}{}", "0".repeat((-point) as usize), significant)
                } else if point as usize >= significant.len() {
                    format!(
                        "{}{}.0",
                        significant,
                        "0".repeat(point as usize - significant.len())
                    )
                } else {
                    format!(
                        "{}.{}",
                        &significant[..point as usize],
                        &significant[point as usize..]
                    )
                };
                fixed.insert_str(0, sign);
                fixed
            }
        } else if f.is_sign_negative() {
            "-0.0".into()
        } else {
            "0.0".into()
        }
    })
}

/// Read one authorized record inside the caller's Store snapshot.
pub fn read(conn: &Connection, account_id: i64, record_id: i64) -> Result<Value, String> {
    let (input, result) = read_detail(conn, account_id, record_id, true, true)?;
    let mut detail = Object::new();
    detail.insert("input".into(), input);
    detail.insert("result".into(), result);
    Ok(Value::Object(detail))
}

/// 只组装结果，主输入仅校验归属，避免通知和摘要读取物化无关输入。
pub(crate) fn read_result(
    conn: &Connection,
    account_id: i64,
    record_id: i64,
) -> Result<Value, String> {
    let (_, result) = read_detail(conn, account_id, record_id, false, true)?;
    Ok(result)
}

/// 仅供冻结的 0037 迁移解码；旧迁移未施加运行时输入及资产归属约束。
pub(crate) fn read_result_for_migration(
    conn: &Connection,
    account_id: i64,
    record_id: i64,
) -> Result<Value, String> {
    let (_, result) = read_detail(conn, account_id, record_id, false, false)?;
    Ok(result)
}

fn read_detail(
    conn: &Connection,
    account_id: i64,
    record_id: i64,
    include_input: bool,
    validate_owners: bool,
) -> Result<(Value, Value), String> {
    let id = json!(record_id);
    let heads = load(conn, "executerecord", "id", &id)?;
    if heads.is_empty() {
        return Err("EXECUTION_NOT_FOUND: execution does not exist".into());
    }
    let head = one(&heads)?;
    if number(head, "account_id")? != account_id {
        return Err("EXECUTION_NOT_FOUND: execution does not exist".into());
    }
    if validate_owners && get(head, "facts_complete")? != &json!(true) {
        return Err(invalid("execution facts are not complete"));
    }
    let primary = if !validate_owners || get(head, "input_id")?.is_null() {
        Value::Null
    } else if include_input {
        input(conn, get(head, "input_id")?, head)?
    } else {
        input_header(conn, get(head, "input_id")?, head)?;
        Value::Null
    };
    let extensions = load(conn, "execution_extension", "record_id", &id)?;
    let extension = one(&extensions)?;
    let kind = text(extension, "root_kind")?;
    // Resolve references even for malformed result roots, as the Python repository does.
    let result_input = match text(head, "result_input_kind")? {
        "value" if validate_owners => Some(input(conn, get(head, "result_input_id")?, head)?),
        "value" => {
            let id = get(head, "result_input_id")?;
            let rows = load(conn, "execution_input", "id", id)?;
            Some(decode_input_value(conn, id, one(&rows)?)?)
        }
        "null" => Some(Value::Null),
        "invalid" => Some(get(head, "result_input_value")?.clone()),
        "absent" => None,
        _ => return Err(invalid("unknown result input state")),
    };
    // Asset owners are checked before root dispatch, including scalar/null result roots.
    let mut asset_fragment = Object::new();
    if validate_owners || kind == "object" {
        assets_with_ownership(conn, &id, head, &mut asset_fragment, validate_owners)?;
    }
    let result = if kind != "object" {
        object(get(extension, "audit_evidence")?)?;
        let value = get(extension, "root_value")?;
        let valid = match kind {
            "null" => value.is_null(),
            "empty_list" => value.as_array().is_some_and(Vec::is_empty),
            "scalar" => {
                value.is_string()
                    || value.is_boolean()
                    || value.is_number()
                    || value
                        .as_object()
                        .is_some_and(|m| m.len() == 1 && m.contains_key("invalid_number"))
            }
            _ => false,
        };
        if !valid {
            return Err(invalid("result root state disagrees with value"));
        }
        value.clone()
    } else {
        let mut result = fields(head, HEAD)?;
        match text(head, "termination_kind")? {
            "absent" => {}
            "null" => {
                result.insert("termination".into(), Value::Null);
            }
            "invalid" => {
                result.insert(
                    "termination".into(),
                    get(object(get(head, "termination_evidence")?)?, "value")?.clone(),
                );
            }
            "value" => {
                let mut typed = Object::new();
                for &key in TERM {
                    typed.insert(
                        key.into(),
                        get(head, &format!("termination_{key}"))?.clone(),
                    );
                }
                let evidence = get(head, "termination_evidence")?;
                let mut term = columns(&typed, TERM, evidence)?;
                match text(head, "termination_cancel_ids_kind")? {
                    "absent" => {}
                    "null" => {
                        term.insert("cancel_failed_order_ids".into(), Value::Null);
                    }
                    "invalid" => {
                        term.insert(
                            "cancel_failed_order_ids".into(),
                            get(object(evidence)?, "cancel_ids_value")?.clone(),
                        );
                    }
                    "value" => {
                        let rows = ordered(
                            load(
                                conn,
                                "execution_termination_cancel_failure",
                                "record_id",
                                &id,
                            )?,
                            get(head, "termination_cancel_count")?,
                        )?;
                        let mut values = Vec::new();
                        let mut invalid_ids = Object::new();
                        for row in rows {
                            values.push(get(&row, "order_id")?.clone());
                            if let Some(value) = object(get(&row, "audit_evidence")?)?
                                .get("invalid_fields")
                                .and_then(Value::as_object)
                                .and_then(|m| m.get("order_id"))
                            {
                                invalid_ids
                                    .insert(number(&row, "ordinal")?.to_string(), value.clone());
                            }
                        }
                        term.insert("cancel_failed_order_ids".into(), Value::Array(values));
                        if !invalid_ids.is_empty() {
                            let audit = term.entry("audit_evidence").or_insert_with(|| json!({}));
                            audit
                                .as_object_mut()
                                .ok_or_else(|| invalid("invalid termination evidence"))?
                                .insert(
                                    "invalid_cancel_order_ids".into(),
                                    Value::Object(invalid_ids),
                                );
                        }
                    }
                    _ => return Err(invalid("unknown termination cancel state")),
                }
                result.insert("termination".into(), Value::Object(term));
            }
            _ => return Err(invalid("unknown termination state")),
        }
        symbols(conn, &id, &mut result)?;
        collections(conn, &id, &mut result, false)?;
        if let Some(layout) = extension.get("legacy_trades") {
            account_trades(conn, &id, layout, &mut result)?;
        } else {
            collections(conn, &id, &mut result, true)?;
        }
        merge(&mut result, asset_fragment)?;
        merge(&mut result, fields(extension, &["memory", "extra"])?)?;
        if let Some(value) = result_input {
            result.insert("inputs".into(), value);
        }
        Value::Object(result)
    };
    Ok((primary, result))
}

type Object = Map<String, Value>;
type Rows = Vec<Object>;
fn invalid(message: impl std::fmt::Display) -> String {
    format!("INVALID_DATA: {message}")
}
fn db(error: rusqlite::Error) -> String {
    format!("EXECUTION_READ_ERROR: {error}")
}
fn get<'a>(row: &'a Object, key: &str) -> Result<&'a Value, String> {
    row.get(key)
        .ok_or_else(|| invalid(format!("missing column {key}")))
}
fn text<'a>(row: &'a Object, key: &str) -> Result<&'a str, String> {
    get(row, key)?
        .as_str()
        .ok_or_else(|| invalid(format!("invalid text {key}")))
}
fn number(row: &Object, key: &str) -> Result<i64, String> {
    get(row, key)?
        .as_i64()
        .ok_or_else(|| invalid(format!("invalid integer {key}")))
}
fn object(value: &Value) -> Result<&Object, String> {
    value.as_object().ok_or_else(|| invalid("expected object"))
}
fn one(rows: &Rows) -> Result<&Object, String> {
    if rows.len() != 1 {
        return Err(invalid("expected exactly one fact"));
    }
    Ok(&rows[0])
}
pub(crate) fn load(
    conn: &Connection,
    table: &str,
    column: &str,
    value: &Value,
) -> Result<Rows, String> {
    let mut statement = conn
        .prepare_cached(&format!("SELECT * FROM {table} WHERE {column}=?1"))
        .map_err(db)?;
    let parameter = match value {
        Value::String(s) => rusqlite::types::Value::Text(s.clone()),
        Value::Number(n) => rusqlite::types::Value::Integer(
            n.as_i64().ok_or_else(|| invalid("invalid identifier"))?,
        ),
        _ => return Err(invalid("invalid identifier")),
    };
    let mut cursor = statement.query([parameter]).map_err(db)?;
    let mut result = Vec::new();
    while let Some(row) = cursor.next().map_err(db)? {
        result.push(decode(row, table)?);
    }
    Ok(result)
}
pub(crate) fn decode(row: &Row<'_>, table: &str) -> Result<Object, String> {
    let mut item = Object::new();
    for (index, name) in row.as_ref().column_names().iter().enumerate() {
        if table == "executerecord" && ["raw_input", "raw_result"].contains(name) {
            continue;
        }
        // Frozen business0037 schema; algorithm is JSON only on execution_input.
        let json_column = matches!(
            (table, *name),
            ("account_trade", "reference")
                | ("execution_extension", "legacy_trades")
                | (_, "audit_evidence")
                | ("notification_event", "context")
                | (
                    "executerecord",
                    "result_input_value" | "termination_evidence"
                )
                | (
                    "execution_input",
                    "root_value"
                        | "algorithm"
                        | "symbol_algorithms"
                        | "trade_rules"
                        | "futures_close_policy"
                        | "feishu_key"
                        | "feishu_account"
                        | "extra"
                )
                | ("execution_termination_cancel_failure", "order_id")
                | (
                    "execution_symbol_collection"
                        | "execution_symbol_result"
                        | "execution_symbol_sizing"
                        | "execution_symbol_conversion"
                        | "execution_symbol_tick"
                        | "execution_symbol_target",
                    "invalid_value"
                )
                | ("execution_symbol_result", "memory")
                | (
                    "execution_symbol_conversion" | "business_trade_conversion",
                    "reference"
                )
                | ("execution_symbol_tick", "extra" | "bids" | "asks")
                | (
                    "business_asset_snapshot",
                    "payload_value" | "positions_value" | "extra"
                )
                | ("business_asset_position", "payload_value" | "extra")
                | ("execution_order_collection", "invalid_value")
                | (
                    "execution_order",
                    "invalid_value"
                        | "order_id"
                        | "extra"
                        | "conversion_invalid_value"
                        | "conversion_reference"
                        | "conversion_evidence"
                )
                | (
                    "business_trade_collection" | "business_trade" | "business_trade_conversion",
                    "malformed_value"
                )
                | (
                    "business_trade" | "account_trade",
                    "trade_id" | "order_id" | "extra"
                )
                | ("execution_extension", "memory" | "extra" | "root_value")
        );
        let bool_column = matches!(
            (table, *name),
            (
                "executerecord",
                "success"
                    | "facts_complete"
                    | "termination_cancel_attempted"
                    | "termination_forced"
                    | "termination_cancel_unconfirmed"
            ) | (
                "execution_symbol_result",
                "success" | "sizing_recorded" | "tick_recorded"
            ) | (
                "execution_symbol_sizing" | "business_trade" | "account_trade",
                "conversion_recorded"
            ) | ("execution_symbol_tick", "book_valid")
                | ("business_asset_snapshot", "observation_valid")
        );
        let value = match row.get_ref(index).map_err(db)? {
            ValueRef::Null => Value::Null,
            ValueRef::Integer(n) if bool_column => json!(n != 0),
            ValueRef::Integer(n) => json!(n),
            ValueRef::Real(n) => Value::Number(
                serde_json::Number::from_f64(n).ok_or_else(|| invalid("nonfinite column"))?,
            ),
            ValueRef::Text(bytes) => {
                let s = std::str::from_utf8(bytes).map_err(invalid)?;
                if table == "notification_event" && *name == "context" {
                    crate::json_codec::parse(s).map_err(invalid)?
                } else if json_column {
                    serde_json::from_str(s).map_err(invalid)?
                } else {
                    json!(s)
                }
            }
            ValueRef::Blob(_) => return Err(invalid("unexpected fact blob")),
        };
        item.insert((*name).into(), value);
    }
    crate::time_us::decode_columns(table, &mut item)?;
    Ok(item)
}
pub(crate) fn restore_facts(view: &mut Object, names: &[&str]) {
    let Some(Value::Object(extra)) = view.get_mut("extra") else {
        return;
    };
    let facts: Vec<_> = names
        .iter()
        .filter_map(|&key| extra.remove(key).map(|value| (key.to_owned(), value)))
        .collect();
    if extra.is_empty() && !facts.is_empty() {
        view.remove("extra");
    }
    view.extend(facts);
}

pub(crate) fn columns(row: &Object, fields: &[&str], evidence: &Value) -> Result<Object, String> {
    let mut evidence = object(evidence)?.clone();
    let null_fields = evidence.remove("explicit_null_fields").unwrap_or(json!([]));
    let null_fields = null_fields
        .as_array()
        .filter(|fields| fields.iter().all(Value::is_string))
        .ok_or_else(|| invalid("invalid explicit null fields"))?;
    let mut result = Object::new();
    for &key in fields {
        let value = get(row, key)?;
        if !value.is_null() || fields.len() == 1 || null_fields.iter().any(|field| field == key) {
            result.insert(key.into(), value.clone());
        }
    }
    if let Some(sizing) = evidence.get_mut("sizing").and_then(Value::as_object_mut) {
        if sizing.remove("explicit_null_fields").is_some() && sizing.is_empty() {
            evidence.remove("sizing");
        }
    }
    if !evidence.is_empty() {
        result.insert("audit_evidence".into(), Value::Object(evidence));
    }
    Ok(result)
}
fn fields(row: &Object, names: &[&str]) -> Result<Object, String> {
    columns(row, names, get(row, "audit_evidence")?)
}
fn ordered(mut rows: Rows, count: &Value) -> Result<Rows, String> {
    rows.sort_by_key(|r| r.get("ordinal").and_then(Value::as_i64).unwrap_or(-1));
    if count.as_i64() != Some(rows.len() as i64) {
        return Err(invalid("incomplete collection facts"));
    }
    for (index, row) in rows.iter().enumerate() {
        if number(row, "ordinal")? != index as i64 {
            return Err(invalid("invalid occurrence sequence"));
        }
    }
    Ok(rows)
}
fn pointer(path: &str, key: &str) -> String {
    format!("{path}/{}", key.replace('~', "~0").replace('/', "~1"))
}
fn merge(target: &mut Object, fragment: Object) -> Result<(), String> {
    for (key, value) in fragment {
        if let Some(existing) = target.get_mut(&key) {
            match (existing, value) {
                (Value::Object(a), Value::Object(b)) => merge(a, b)?,
                (existing, value) if *existing == value => {}
                _ => return Err(invalid(format!("conflicting fact field {key}"))),
            }
        } else {
            target.insert(key, value);
        }
    }
    Ok(())
}
fn put(result: &mut Object, path: &str, value: Value) -> Result<(), String> {
    let parts = path
        .strip_prefix('/')
        .ok_or_else(|| invalid("invalid fact path"))?
        .split('/')
        .map(|s| {
            if s.split('~')
                .skip(1)
                .any(|escape| !escape.starts_with(['0', '1']))
            {
                return Err(invalid("invalid fact path"));
            }
            Ok(s.replace("~1", "/").replace("~0", "~"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    if !(parts.len() == 1 || parts.len() == 3 && parts[0] == "symbol_results") {
        return Err(invalid("unsupported fact path"));
    }
    let mut fragment = value;
    for part in parts.iter().rev() {
        let mut map = Object::new();
        map.insert(part.clone(), fragment);
        fragment = Value::Object(map);
    }
    let Value::Object(fragment) = fragment else {
        return Err(invalid("expected object"));
    };
    merge(result, fragment)
}
fn assets_with_ownership(
    conn: &Connection,
    id: &Value,
    record: &Object,
    result: &mut Object,
    validate_owners: bool,
) -> Result<(), String> {
    let mut bindings = load(conn, "business_asset_binding", "record_id", id)?;
    if !validate_owners && bindings.is_empty() {
        bindings = load(conn, "business_asset_snapshot", "record_id", id)?;
    }
    bindings.sort_by_key(|r| r.get("ordinal").and_then(Value::as_i64).unwrap_or(-1));
    for binding in bindings {
        let mut statement = conn
            .prepare("SELECT * FROM business_asset_snapshot WHERE asset_id=?1")
            .map_err(db)?;
        let mut root_cursor = statement.query([text(&binding, "asset_id")?]).map_err(db)?;
        let root_row = root_cursor
            .next()
            .map_err(db)?
            .ok_or_else(|| invalid("expected exactly one fact"))?;
        let decoded = decode(root_row, "business_asset_snapshot")?;
        let root = &decoded;
        if validate_owners && get(root, "record_id")?.is_null() {
            let input_id = get(root, "input_id")?;
            if input_id.is_null()
                || !(input_id == get(record, "input_id")?
                    || input_id == get(record, "result_input_id")?)
            {
                return Err(invalid("asset input does not belong to execution"));
            }
            let owners = load(conn, "execution_input", "id", input_id)?;
            let owner = one(&owners)?;
            let execution = if get(owner, "owner_execution_id")?.is_null() {
                get(owner, "execution_id")?
            } else {
                get(owner, "owner_execution_id")?
            };
            if get(owner, "account_id")? != get(record, "account_id")?
                || execution != get(record, "execution_id")?
                || !get(owner, "execution_id")?.is_null()
                    && get(owner, "execution_id")? != get(record, "execution_id")?
            {
                return Err(invalid("asset owner mismatch"));
            }
            if text(root, "path")? != "/after_account_assets"
                || text(root, "scope")? != "after_pending"
                || text(&binding, "path")? != "/account_assets"
                || text(&binding, "scope")? != "after"
            {
                return Err(invalid("invalid indirect asset binding"));
            }
        } else if validate_owners {
            if get(root, "record_id")? != id {
                return Err(invalid("asset belongs to another execution"));
            }
            for key in ["path", "scope", "ordinal", "map_key"] {
                if get(root, key)? != get(&binding, key)? {
                    return Err(invalid("asset occurrence mismatch"));
                }
            }
        }
        let asset_id = text(root, "asset_id")?;
        let mut statement = conn
            .prepare("SELECT * FROM business_asset_position WHERE asset_id=?1 ORDER BY ordinal")
            .map_err(db)?;
        let mut cursor = statement.query([asset_id]).map_err(db)?;
        let mut positions = Vec::new();
        while let Some(row) = cursor.next().map_err(db)? {
            positions.push((
                row.get("ordinal").map_err(db)?,
                crate::assets::position(row)?,
            ));
        }
        let value = if text(root, "payload_kind")? == "object" {
            crate::assets::observation(root_row, &positions)?
        } else {
            get(root, "payload_value")?.clone()
        };
        if root_cursor.next().map_err(db)?.is_some() {
            return Err(invalid("expected exactly one fact"));
        }
        let scope = text(&binding, "scope")?;
        if scope == "symbol" {
            put(
                result,
                &pointer(
                    &pointer("/symbol_results", text(&binding, "map_key")?),
                    "account_assets",
                ),
                value,
            )?;
        } else {
            let key = match scope {
                "before" => "before_account_assets",
                "after_pending" => "after_account_assets",
                _ => "account_assets",
            };
            result.insert(key.into(), value);
        }
    }
    Ok(())
}
const INPUT: &[&str] = &[
    "channel_type",
    "execution_timeout",
    "algorithm",
    "symbol_algorithms",
    "trade_rules",
    "futures_close_policy",
    "feishu_key",
    "feishu_account",
    "extra",
];
fn input_header(conn: &Connection, id: &Value, record: &Object) -> Result<Object, String> {
    let rows = load(conn, "execution_input", "id", id)?;
    let head = one(&rows)?;
    let owner = if get(head, "owner_execution_id")?.is_null() {
        get(head, "execution_id")?
    } else {
        get(head, "owner_execution_id")?
    };
    if get(head, "account_id")? != get(record, "account_id")?
        || owner != get(record, "execution_id")?
    {
        return Err(invalid("input belongs to another account or execution"));
    }
    if get(record, "execution_id")?.is_null() {
        let shared:bool=conn.query_row("SELECT EXISTS(SELECT 1 FROM executerecord WHERE id!=?1 AND (input_id=?2 OR result_input_id=?2))",rusqlite::params![number(record,"id")?,id.as_str().ok_or_else(||invalid("invalid input id"))?],|r|r.get(0)).map_err(db)?;
        if shared {
            return Err(invalid("anonymous execution input is shared"));
        }
    }
    Ok(head.clone())
}

pub(crate) fn input(conn: &Connection, id: &Value, record: &Object) -> Result<Value, String> {
    let head = input_header(conn, id, record)?;
    decode_input_value(conn, id, &head)
}

fn decode_input_value(conn: &Connection, id: &Value, head: &Object) -> Result<Value, String> {
    if text(head, "root_kind")? != "object" {
        return Ok(get(head, "root_value")?.clone());
    }
    load_input_children(conn, id, head)
}

pub(crate) fn load_input_children(
    conn: &Connection,
    id: &Value,
    head: &Object,
) -> Result<Value, String> {
    let targets = load(conn, "execution_input_target", "input_id", id)?;
    let symbols = load(conn, "execution_input_symbol", "input_id", id)?;
    let plans = load(conn, "execution_input_plan", "input_id", id)?;
    decode_input(head, &targets, &symbols, &plans)
}

/// 冻结输入的读端口径:事实行到业务 DTO,供详情与重放比较共用。
pub(crate) fn decode_input(
    head: &Object,
    targets: &Rows,
    symbols: &Rows,
    plans: &Rows,
) -> Result<Value, String> {
    if text(head, "root_kind")? != "object" {
        return Ok(get(head, "root_value")?.clone());
    }
    let mut result = fields(head, INPUT)?;
    restore_facts(&mut result, INPUT_FACTS);
    // 扩展字段沿用审计列保存，读回时恢复业务字段，无需修改已发布表结构。
    if let Some(products) = get(head, "audit_evidence")?
        .get("unrecognized_fields")
        .and_then(|fields| fields.get("product_algorithms"))
    {
        result.insert("product_algorithms".into(), products.clone());
    }
    if let Some(mode) = head.get("target_mode").filter(|mode| !mode.is_null()) {
        result.insert("target_mode".into(), mode.clone());
    }
    for role in [
        "curr_target",
        "last_target",
        "strategy_target",
        "forbidden_symbols",
        "risk_symbols",
        "sizing_context",
    ] {
        let state = text(head, &format!("{role}_state"))?;
        let value = match state {
            "absent" => continue,
            "null" | "invalid" => Value::Null,
            "value" if role == "sizing_context" => Value::Object(columns(
                head,
                &["long_leverage", "short_leverage", "weight_precision"],
                object(get(head, "audit_evidence")?)?
                    .get("sizing")
                    .unwrap_or(&json!({})),
            )?),
            "value" if role.ends_with("target") => {
                let members = targets
                    .iter()
                    .filter(|r| r.get("role") == Some(&json!(role)))
                    .collect::<Vec<_>>();
                if get(head, &format!("{role}_count"))?.as_i64() != Some(members.len() as i64) {
                    return Err(invalid("incomplete frozen targets"));
                }
                let mut map = Object::new();
                for row in members {
                    map.insert(text(row, "map_key")?.into(), get(row, "value")?.clone());
                }
                Value::Object(map)
            }
            "value" => Value::Array(
                ordered(
                    symbols
                        .iter()
                        .filter(|r| r.get("role") == Some(&json!(role)))
                        .cloned()
                        .collect(),
                    get(head, &format!("{role}_count"))?,
                )?
                .iter()
                .map(|r| get(r, "value").cloned())
                .collect::<Result<_, _>>()?,
            ),
            _ => return Err(invalid("unknown input collection state")),
        };
        result.insert(role.into(), value);
    }
    let mut plan = Object::new();
    for (role, key, out) in [
        ("quantities", "quantity", "quantities"),
        ("target_units", "units", "units"),
    ] {
        match text(head, &format!("{role}_state"))? {
            "absent" => {}
            "null" | "invalid" => {
                plan.insert(out.into(), Value::Null);
            }
            "value" => {
                let members = plans
                    .iter()
                    .filter(|r| r.get(&format!("{key}_state")) != Some(&json!("absent")))
                    .collect::<Vec<_>>();
                if get(head, &format!("{role}_count"))?.as_i64() != Some(members.len() as i64) {
                    return Err(invalid("incomplete frozen quantity plan"));
                }
                let mut map = Object::new();
                for row in members {
                    map.insert(text(row, "symbol")?.into(), get(row, key)?.clone());
                }
                plan.insert(out.into(), Value::Object(map));
            }
            _ => return Err(invalid("unknown plan state")),
        }
    }
    if !plans.is_empty() {
        let mut states = Object::new();
        for row in plans.iter() {
            states.insert(
                text(row, "symbol")?.into(),
                json!({"quantity":get(row,"quantity_state")?,"units":get(row,"units_state")?}),
            );
        }
        plan.insert("availability".into(), Value::Object(states));
    }
    if !plan.is_empty() {
        result.insert("plan".into(), Value::Object(plan));
    }
    Ok(Value::Object(result))
}
const HEAD: &[&str] = &[
    "symbol",
    "technical_detail",
    "status",
    "task_status",
    "error",
    "outcome",
    "outcome_reason",
    "reason_code",
    "msg",
    "execution_kind",
    "channel_type",
    "execution_time",
    "success",
];
const TERM: &[&str] = &[
    "reason",
    "mode",
    "trigger",
    "requested_at",
    "acked_at",
    "finished_at",
    "cancel_attempted",
    "forced",
    "cancel_unconfirmed",
];
const SYMBOL: &[&str] = &[
    "symbol",
    "algorithm",
    "status",
    "error",
    "technical_detail",
    "reason_code",
    "outcome",
    "outcome_reason",
    "target_volume",
    "final_volume",
    "success",
    "memory",
];
const SIZING: &[&str] = &[
    "symbol",
    "sizing_mode",
    "status",
    "reason_code",
    "account_weight",
    "equity",
    "reference_price",
    "unit_multiplier",
    "unit_notional",
    "target_notional",
    "raw_quantity",
    "target_quantity",
    "current_quantity",
    "quantity_step",
    "min_quantity",
    "min_notional",
];
const CONVERSION: &[&str] = &["price_currency", "value_currency", "rate", "reference"];
const ORDER: &[&str] = &[
    "order_id",
    "symbol",
    "direction",
    "order_type",
    "volume",
    "price",
    "status",
    "filled_volume",
    "avg_price",
    "create_time",
    "update_time",
    "update_timestamp",
    "remaining_volume",
    "filled_ratio",
    "extra",
];
const TRADE: &[&str] = &[
    "trade_id",
    "order_id",
    "symbol",
    "trade_volume",
    "trade_price",
    "trade_value",
    "trade_time",
    "extra",
];
fn availability(view: &mut Object, row: &Object, keys: &[&str]) -> Result<(), String> {
    let mut states = Object::new();
    for &key in keys {
        let state = text(row, &format!("{key}_state"))?;
        if !["absent", "null", "invalid", "value"].contains(&state) {
            return Err(invalid("unknown availability"));
        }
        states.insert(key.into(), json!(state));
        if state == "null" {
            view.insert(key.into(), Value::Null);
        }
    }
    view.insert("availability".into(), Value::Object(states));
    Ok(())
}
fn node(row: &Object, specs: &[&str]) -> Result<Value, String> {
    object(get(row, "audit_evidence")?)?;
    match text(row, "node_kind")? {
        "value" => Ok(get(row, "invalid_value")?.clone()),
        "object" => Ok(Value::Object(fields(row, specs)?)),
        _ => Err(invalid("invalid node kind")),
    }
}
fn find<'a>(rows: &'a Rows, key: &str, value: &str) -> Result<Option<&'a Object>, String> {
    let mut matches = rows
        .iter()
        .filter(|r| r.get(key).and_then(Value::as_str) == Some(value));
    let found = matches.next();
    if matches.next().is_some() {
        return Err(invalid("duplicate fact path"));
    }
    Ok(found)
}

fn symbols(conn: &Connection, id: &Value, result: &mut Object) -> Result<(), String> {
    let collections = load(conn, "execution_symbol_collection", "record_id", id)?;
    let results = load(conn, "execution_symbol_result", "record_id", id)?;
    let sizings = load(conn, "execution_symbol_sizing", "record_id", id)?;
    let conversions = load(conn, "execution_symbol_conversion", "record_id", id)?;
    let ticks = load(conn, "execution_symbol_tick", "record_id", id)?;
    let targets = load(conn, "execution_symbol_target", "record_id", id)?;
    for rows in [
        &collections,
        &results,
        &sizings,
        &conversions,
        &ticks,
        &targets,
    ] {
        let mut paths = std::collections::HashSet::new();
        for row in rows {
            if !paths.insert(text(row, "path")?) {
                return Err(invalid("duplicate symbol fact path"));
            }
        }
    }
    let mut tick_names = vec![
        "symbol".to_string(),
        "last_price".into(),
        "bids".into(),
        "asks".into(),
    ];
    tick_names.extend(
        [
            "volume",
            "turnover",
            "timestamp",
            "update_time",
            "timestamp_datetime",
            "book_valid",
            "extra",
        ]
        .iter()
        .map(|s| s.to_string()),
    );
    let tick_refs = tick_names.iter().map(String::as_str).collect::<Vec<_>>();
    for name in ["symbol_results", "first_ticks", "target_volume"] {
        let path = format!("/{name}");
        let Some(root) = find(&collections, "path", &path)? else {
            continue;
        };
        let mut value = node(root, &[])?;
        if let Some(map) = value.as_object_mut() {
            let source = if name == "symbol_results" {
                &results
            } else if name == "first_ticks" {
                &ticks
            } else {
                &targets
            };
            let members = ordered(
                source
                    .iter()
                    .filter(|r| {
                        r.get("path")
                            .and_then(Value::as_str)
                            .is_some_and(|p| p.starts_with(&format!("{path}/")))
                    })
                    .cloned()
                    .collect(),
                get(root, "member_count")?,
            )?;
            for row in members {
                let key = text(&row, "map_key")?;
                let child = text(&row, "path")?;
                if child != pointer(&path, key) {
                    return Err(invalid("invalid symbol occurrence"));
                }
                let mut item = if name == "first_ticks" {
                    node(&row, &tick_refs)?
                } else {
                    node(
                        &row,
                        if name == "symbol_results" {
                            SYMBOL
                        } else {
                            &["value"]
                        },
                    )?
                };
                if name == "first_ticks" {
                    if let Some(view) = item.as_object_mut() {
                        restore_facts(view, TICK_FACTS);
                    }
                } else if name == "symbol_results" {
                    if let Some(view) = item.as_object_mut() {
                        // 0036 的扩展证据保存新增字段，读取时恢复交易与持仓的独立结论。
                        for key in ["start_volume", "expected_volume", "position_confirmed"] {
                            if let Some(value) =
                                row["audit_evidence"]["unrecognized_fields"].get(key)
                            {
                                view.insert(key.into(), value.clone());
                            }
                        }
                        availability(view, &row, &["target_volume", "final_volume"])?;
                        for (field, source, specs, flag) in [
                            ("sizing", &sizings, SIZING, "sizing_recorded"),
                            ("first_tick", &ticks, tick_refs.as_slice(), "tick_recorded"),
                        ] {
                            let nested = pointer(child, field);
                            if let Some(saved) = find(source, "path", &nested)? {
                                let mut decoded = node(saved, specs)?;
                                if field == "first_tick" {
                                    if let Some(tick) = decoded.as_object_mut() {
                                        restore_facts(tick, TICK_FACTS);
                                    }
                                } else if field == "sizing" {
                                    if let Some(sizing) = decoded.as_object_mut() {
                                        let conversion_path = pointer(&nested, "value_conversion");
                                        if let Some(conversion) =
                                            find(&conversions, "path", &conversion_path)?
                                        {
                                            sizing.insert(
                                                "value_conversion".into(),
                                                node(conversion, CONVERSION)?,
                                            );
                                        } else if get(saved, "conversion_recorded")? == &json!(true)
                                        {
                                            return Err(invalid("missing sizing conversion"));
                                        }
                                    }
                                }
                                view.insert(field.into(), decoded);
                            } else if get(&row, flag)? == &json!(true) {
                                return Err(invalid("missing nested symbol fact"));
                            }
                        }
                    }
                } else if name == "target_volume" {
                    if let Some(target) = item.as_object() {
                        if let Some(evidence) = target.get("audit_evidence") {
                            let fragment = json!({"audit_evidence":{"invalid_target_values":{"target_volume":{key:evidence}}}});
                            merge(result, object(&fragment)?.clone())?;
                        }
                        item = get(target, "value")?.clone();
                    }
                }
                map.insert(key.into(), item);
            }
        }
        result.insert(name.into(), value);
    }
    Ok(())
}
pub(crate) fn collections(
    conn: &Connection,
    id: &Value,
    result: &mut Object,
    trade: bool,
) -> Result<(), String> {
    let (collection_table, item_table) = if trade {
        (
            "business_trade_collection",
            crate::business_facts_ops::result_trades::table(conn).map_err(|e| e.to_string())?,
        )
    } else {
        ("execution_order_collection", "execution_order")
    };
    let state_field = if trade { "state" } else { "kind" };
    let path_field = if trade { "collection_path" } else { "path" };
    let count_field = if trade { "member_count" } else { "item_count" };
    let invalid_field = if trade {
        "malformed_value"
    } else {
        "invalid_value"
    };
    let specs = if trade { TRADE } else { ORDER };
    let ids: &[&str] = if trade {
        &["trade_id", "order_id"]
    } else {
        &["order_id"]
    };
    let invalid_states: &[&str] = if trade {
        &["malformed"]
    } else {
        &["null", "invalid"]
    };
    let roots = load(conn, collection_table, "record_id", id)?;
    let items = load(conn, item_table, "record_id", id)?;
    let conversions = if trade {
        load(conn, "business_trade_conversion", "record_id", id)?
    } else {
        Vec::new()
    };
    let mut consumed = 0;
    for root in roots {
        let path = text(&root, "path")?;
        let state = text(&root, state_field)?;
        let value = if state == "array" {
            let members = ordered(
                items
                    .iter()
                    .filter(|r| r.get(path_field).and_then(Value::as_str) == Some(path))
                    .cloned()
                    .collect(),
                get(&root, count_field)?,
            )?;
            consumed += members.len();
            let mut values = Vec::new();
            for row in members {
                let state = text(&row, state_field)?;
                if state != "object" {
                    if !invalid_states.contains(&state) {
                        return Err(invalid("unknown item state"));
                    }
                    values.push(get(&row, invalid_field)?.clone());
                    continue;
                }
                let mut view = fields(&row, specs)?;
                restore_facts(&mut view, if trade { TRADE_FACTS } else { ORDER_FACTS });
                if trade && view.contains_key("offset_flag") {
                    match view.get("direction").and_then(Value::as_str) {
                        Some("0") => view["direction"] = json!("BUY"),
                        Some("1") => view["direction"] = json!("SELL"),
                        _ => {}
                    }
                }
                availability(&mut view, &row, ids)?;
                if trade {
                    let conversion = find(&conversions, "trade_path", text(&row, "path")?)?;
                    if let Some(saved) = conversion {
                        view.insert(
                            "value_conversion".into(),
                            if text(saved, "state")? == "object" {
                                Value::Object(fields(saved, CONVERSION)?)
                            } else {
                                get(saved, "malformed_value")?.clone()
                            },
                        );
                    } else if get(&row, "conversion_recorded")? == &json!(true) {
                        return Err(invalid("missing trade conversion"));
                    }
                } else {
                    match get(&row, "conversion_kind")? {
                        Value::Null => {}
                        Value::String(kind) if kind == "object" => {
                            let mut typed = Object::new();
                            for &field in CONVERSION {
                                typed.insert(
                                    field.into(),
                                    get(&row, &format!("conversion_{field}"))?.clone(),
                                );
                            }
                            view.insert(
                                "value_conversion".into(),
                                Value::Object(columns(
                                    &typed,
                                    CONVERSION,
                                    get(&row, "conversion_evidence")?,
                                )?),
                            );
                        }
                        Value::String(kind) if ["null", "invalid"].contains(&kind.as_str()) => {
                            view.insert(
                                "value_conversion".into(),
                                get(&row, "conversion_invalid_value")?.clone(),
                            );
                        }
                        _ => return Err(invalid("unknown order conversion kind")),
                    }
                }
                values.push(Value::Object(view));
            }
            Value::Array(values)
        } else if invalid_states.contains(&state) {
            get(&root, invalid_field)?.clone()
        } else {
            return Err(invalid("unknown collection kind"));
        };
        if trade {
            let target = match get(&root, "map_key")? {
                Value::Null => "/trades".into(),
                Value::String(key) => pointer(&pointer("/symbol_results", key), "trades"),
                _ => return Err(invalid("invalid trade map key")),
            };
            put(result, &target, value)?;
        } else {
            let parts = path.split('/').collect::<Vec<_>>();
            if !(path == "/orders"
                || parts.len() == 4 && parts[1] == "symbol_results" && parts[3] == "orders")
            {
                return Err(invalid("unsupported order collection path"));
            }
            put(result, path, value)?;
        }
    }
    if !trade && consumed != items.len() {
        return Err(invalid("orphan order facts"));
    }
    Ok(())
}

// 收尾结果只描述当时的决策。按账户和执行归属读取成交，迟到回报无需改写执行记录。
fn account_trades(
    conn: &Connection,
    id: &Value,
    layout: &Value,
    result: &mut Object,
) -> Result<(), String> {
    let mut groups = std::collections::BTreeMap::<Option<String>, Value>::new();
    if let Some(roots) = layout["collections"].as_array() {
        for root in roots {
            let value = if root["state"] == "array" {
                json!([])
            } else {
                serde_json::from_str(root["malformed_value"].as_str().unwrap_or("null"))
                    .map_err(invalid)?
            };
            groups.insert(root["map_key"].as_str().map(str::to_owned), value);
        }
    }
    let mut stmt=conn.prepare("SELECT * FROM (SELECT t.*,m.value AS original,m.value->>'ordinal' AS original_order FROM executerecord e
        JOIN execution_extension x ON x.record_id=e.id
        JOIN account_trade t ON t.account_id=e.account_id AND t.execution_id=e.execution_id
        LEFT JOIN json_each(x.legacy_trades,'$.items') m ON m.value->>'trade_key'=t.trade_key
        WHERE e.id=?1 AND t.supplement IS NULL
        UNION ALL SELECT t.*,m.value,m.value->>'ordinal' FROM executerecord e JOIN execution_extension x ON x.record_id=e.id
        JOIN json_each(x.legacy_trades,'$.items') m JOIN account_trade t ON t.account_id=e.account_id AND t.trade_key=m.value->>'trade_key'
        WHERE e.id=?1 AND t.execution_id IS NULL)
        ORDER BY original_order IS NULL,original_order,trade_time_us,trade_key").map_err(db)?;
    let mut rows = stmt
        .query([id.as_i64().ok_or_else(|| invalid("invalid record"))?])
        .map_err(db)?;
    while let Some(row) = rows.next().map_err(db)? {
        let mut t = decode(row, "account_trade")?;
        let meta: Value =
            serde_json::from_str(t["original"].as_str().unwrap_or("null")).map_err(invalid)?;
        let symbol = t["symbol"]
            .as_str()
            .filter(|name| {
                result
                    .get("symbol_results")
                    .and_then(|s| s.get(*name))
                    .is_some_and(Value::is_object)
            })
            .map(str::to_owned);
        let group = if let Some(path) = meta["collection_path"].as_str() {
            layout["collections"]
                .as_array()
                .and_then(|roots| roots.iter().find(|r| r["path"] == path))
                .and_then(|r| r["map_key"].as_str())
                .map(str::to_owned)
        } else {
            symbol
        };
        let values = groups
            .entry(group)
            .or_insert_with(|| json!([]))
            .as_array_mut()
            .ok_or_else(|| invalid("invalid legacy trade collection"))?;
        if meta["state"] == "malformed" {
            values.push(
                serde_json::from_str(meta["malformed_value"].as_str().unwrap_or("null"))
                    .map_err(invalid)?,
            );
            continue;
        }
        if meta["implicit_symbol"] == 1 {
            t["symbol"] = Value::Null;
        }
        let evidence = serde_json::from_str(meta["audit_evidence"].as_str().unwrap_or("{}"))
            .map_err(invalid)?;
        let mut view = columns(&t, TRADE, &evidence)?;
        restore_facts(&mut view, TRADE_FACTS);
        if view.contains_key("offset_flag") {
            match view.get("direction").and_then(Value::as_str) {
                Some("0") => view["direction"] = json!("BUY"),
                Some("1") => view["direction"] = json!("SELL"),
                _ => {}
            }
        }
        for key in ["trade_id", "order_id"] {
            let default = if t[key].is_null() { "absent" } else { "value" };
            t.insert(
                format!("{key}_state"),
                json!(meta[format!("{key}_state")].as_str().unwrap_or(default)),
            );
        }
        availability(&mut view, &t, &["trade_id", "order_id"])?;
        if meta["conversion_state"] == "object" || !t["rate"].is_null() {
            let evidence =
                serde_json::from_str(meta["conversion_evidence"].as_str().unwrap_or("{}"))
                    .map_err(invalid)?;
            view.insert(
                "value_conversion".into(),
                Value::Object(columns(&t, CONVERSION, &evidence)?),
            );
        } else if meta["conversion_recorded"] == 1 {
            view.insert(
                "value_conversion".into(),
                serde_json::from_str(meta["conversion_invalid"].as_str().unwrap_or("null"))
                    .map_err(invalid)?,
            );
        }
        values.push(Value::Object(view));
    }
    for (symbol, trades) in groups {
        let path = symbol.map_or_else(
            || "/trades".into(),
            |s| pointer(&pointer("/symbol_results", &s), "trades"),
        );
        put(result, &path, trades)?;
    }
    Ok(())
}
