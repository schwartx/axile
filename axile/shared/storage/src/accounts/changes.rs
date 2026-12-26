//! 账户写事务中的参数差异。SQL NULL 表示缺失，文本 null 表示显式置空。
use super::{id, invalid, json_bytes, sql};
use crate::{error::AnalysisError, time_us};
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use std::{collections::BTreeSet, path::Path};

type Result<T> = std::result::Result<T, AnalysisError>;

// 对单个路径段做百分号编码，分隔符只在段间出现。
fn segment(key: &str) -> String {
    key.replace('%', "%25")
        .replace('.', "%2E")
        .replace('*', "%2A")
        .replace('\\', "%5C")
}
fn decode(key: &str) -> String {
    key.replace("%5C", "\\")
        .replace("%2A", "*")
        .replace("%2E", ".")
        .replace("%25", "%")
}

fn algorithm_root(path: &str) -> Option<&str> {
    let mut parts = path.split('.');
    match parts.next()? {
        name @ ("algorithm" | "empty_positions_algorithm") => Some(name),
        "product_algorithms" => {
            let product = parts.next()?;
            (parts.next()? == "algorithm")
                .then(|| &path[.."product_algorithms..algorithm".len() + product.len()])
        }
        _ => None,
    }
}

type Diff<'a> = (String, Option<&'a Value>, Option<&'a Value>);
fn compare<'a>(
    out: &mut Vec<Diff<'a>>,
    field: String,
    old: Option<&'a Value>,
    new: Option<&'a Value>,
) {
    if old == new {
        return;
    }
    let switch = algorithm_root(&field) == Some(&field)
        && (old.is_none()
            || new.is_none()
            || old.and_then(|v| v.get("method")) != new.and_then(|v| v.get("method")));
    if !switch && old.is_none_or(Value::is_object) && new.is_none_or(Value::is_object) {
        let keys = old
            .into_iter()
            .chain(new)
            .filter_map(Value::as_object)
            .flat_map(|m| m.keys())
            .collect::<BTreeSet<_>>();
        if !keys.is_empty() {
            for key in keys {
                compare(
                    out,
                    format!("{field}.{}", segment(key)),
                    old.and_then(|v| v.get(key)),
                    new.and_then(|v| v.get(key)),
                );
            }
            return;
        }
    }
    out.push((field, old, new))
}

pub(super) fn record<'a>(
    c: &Connection,
    account: i64,
    now: &str,
    old: &Value,
    new: &Value,
    fields: impl IntoIterator<Item = &'a str>,
) -> Result<()> {
    let mut diffs = Vec::new();
    let broker_changed = old["broker_type"] != new["broker_type"];
    for name in fields {
        if matches!(name, "updated_at" | "created_at" | "id") {
            continue;
        }
        if broker_changed && matches!(name, "account_config" | "broker_options") {
            continue;
        }
        compare(&mut diffs, name.into(), old.get(name), new.get(name));
    }
    if broker_changed {
        for name in ["account_config", "broker_options"] {
            if name == "account_config" || old[name] != new[name] {
                diffs.push((name.into(), old.get(name), new.get(name)));
            }
        }
    }
    if diffs.is_empty() {
        return Ok(());
    }
    let stamp = time_us::parse(now).map_err(invalid)?;
    // 组号取首行自增 ID，写事务内同一组连续插入。
    let mut group = None;
    let mut stmt = c.prepare(
        "INSERT INTO account_change(change_id,account_id,field,old_value,new_value,created_at_us)
         VALUES(coalesce(?1,(SELECT coalesce(max(seq),0)+1 FROM sqlite_sequence
                             WHERE name='account_change')),?2,?3,?4,?5,?6)"
    ).map_err(sql)?;
    for (field, before, after) in diffs {
        let hidden = hidden_field(&field);
        let row = stmt
            .insert(params![
                group,
                account,
                field,
                history_value(hidden, before),
                history_value(hidden, after),
                stamp
            ])
            .map_err(sql)?;
        group.get_or_insert(row);
    }
    Ok(())
}

fn context_root(field: &str) -> Option<&str> {
    match field.split('.').next()? {
        "account_config" | "broker_options" if field.contains('.') => Some("broker_type"),
        _ => algorithm_root(field).filter(|root| *root != field),
    }
}

fn sensitive(key: &str) -> bool {
    let key = decode(key)
        .to_ascii_lowercase()
        .replace(['_', '-', '.'], "");
    matches!(key.as_str(), "key" | "auth" | "pass" | "pin")
        || [
            "password",
            "passwd",
            "secret",
            "token",
            "apikey",
            "authcode",
            "credential",
            "privatekey",
            "feishukey",
            "webhook",
            "passphrase",
            "authorization",
            "accesskey",
            "pwd",
            "authkey",
            "密码",
            "密钥",
            "授权码",
        ]
        .iter()
        .any(|k| key.contains(k))
}
fn redact(value: &mut Value) {
    match value {
        Value::Object(map) => {
            for (key, v) in map {
                if sensitive(key) {
                    *v = json!("••••")
                } else {
                    redact(v)
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(redact),
        _ => (),
    }
}
fn hidden_field(field: &str) -> bool {
    matches!(
        field.split('.').next(),
        Some("account_config" | "broker_options" | "execution_notification_code")
    ) || field.split('.').any(sensitive)
}
// 先按原值判断差异，再写历史。保留缺失和显式清空的区别，不复制已替换的凭据。
fn history_value(hidden: bool, value: Option<&Value>) -> Option<String> {
    let value = value?;
    if hidden && !value.is_null() {
        return Some(json!("••••").to_string());
    }
    // 算法切换等场景会整组记录，嵌套参数同样按公开历史的规则处理。
    if value.is_object() || value.is_array() {
        let mut stored = value.clone();
        redact(&mut stored);
        return Some(stored.to_string());
    }
    Some(value.to_string())
}

fn public_value(hidden: bool, raw: Option<String>) -> Result<Value> {
    let Some(raw) = raw else {
        return Ok(json!({"missing":true}));
    };
    if hidden {
        return Ok(json!({"hidden":true}));
    }
    let mut v = serde_json::from_str(&raw).map_err(|_| invalid("历史配置格式错误"))?;
    redact(&mut v);
    Ok(json!({"value":v}))
}

// 只为本页涉及的参数批量查找相邻切换，不受筛选和分页截断影响。
fn fill_context(c: &Connection, account: i64, groups: &mut [Value]) -> Result<()> {
    let mut requests = Vec::new();
    for (i, g) in groups.iter().enumerate() {
        for (j, item) in g["items"].as_array().unwrap().iter().enumerate() {
            if let Some(root) = context_root(item["field"].as_str().unwrap()) {
                requests.push(json!([i, j, root, g["change_id"]]));
            }
        }
    }
    if requests.is_empty() {
        return Ok(());
    }
    let mut stmt = c
        .prepare(
            "WITH requested AS (
        SELECT value->>0 i,value->>1 j,value->>2 root,value->>3 boundary FROM json_each(?2)
    )
    SELECT i,j,root,prev.id,prev.new_value,next.id,next.old_value FROM requested
    LEFT JOIN account_change prev ON prev.id=(SELECT max(id) FROM account_change
        WHERE account_id=?1 AND field=root AND id<boundary)
    LEFT JOIN account_change next ON next.id=(SELECT min(id) FROM account_change
        WHERE account_id=?1 AND field=root AND id>=boundary)",
        )
        .map_err(sql)?;
    let mut rows = stmt
        .query(params![account, json!(requests).to_string()])
        .map_err(sql)?;
    let mut current = None;
    while let Some(row) = rows.next().map_err(sql)? {
        let i: usize = row.get(0).map_err(sql)?;
        let j: usize = row.get(1).map_err(sql)?;
        let root: String = row.get(2).map_err(sql)?;
        let column = if row.get::<_, Option<i64>>(3).map_err(sql)?.is_some() {
            Some(4)
        } else if row.get::<_, Option<i64>>(5).map_err(sql)?.is_some() {
            Some(6)
        } else {
            None
        };
        let boundary;
        let value = if let Some(col) = column {
            boundary = row
                .get::<_, Option<String>>(col)
                .map_err(sql)?
                .and_then(|v| serde_json::from_str::<Value>(&v).ok())
                .unwrap_or(Value::Null);
            &boundary
        } else {
            if current.is_none() {
                current = super::snapshot_on(c, account)?;
            }
            root.split('.')
                .fold(current.as_ref().unwrap(), |v, key| &v[decode(key)])
        };
        let name = if root == "broker_type" {
            value
        } else {
            &value["method"]
        };
        groups[i]["items"][j]["context"] = json!(name.as_str().unwrap_or("未知"));
    }
    Ok(())
}

pub(crate) fn list_json(path: &str, request: &Value) -> Result<Vec<u8>> {
    let account = id(request)?;
    let field = request["field"].as_str().unwrap_or("");
    let category = field.strip_suffix(".*");
    let method = field
        .strip_suffix(".method")
        .filter(|root| algorithm_root(root) == Some(root));
    let filter = category.or(method).unwrap_or(field);
    let time = |name: &str| {
        request[name]
            .as_str()
            .map(time_us::parse)
            .transpose()
            .map_err(invalid)
    };
    let (start, end) = (time("start")?, time("end")?);
    let limit = request["limit"].as_i64().unwrap_or(100).clamp(1, 500);
    let skip = request["skip"].as_i64().unwrap_or(0).max(0);
    crate::with_read_snapshot(Path::new(path), |c| {
        super::require_archive_state_on(c, account)?;
        let predicate = if filter.is_empty() {
            "?2=''"
        } else if category.is_some() {
            "(field=?2 OR substr(field,1,length(?2)+1)=?2||'.')"
        } else {
            "field=?2"
        };
        let matched = format!(
            "FROM account_change WHERE account_id=?1 AND {predicate}
             AND (?3 IS NULL OR created_at_us>=?3) AND (?4 IS NULL OR created_at_us<=?4)"
        );
        let count: i64 = c
            .query_row(
                &format!("SELECT count(DISTINCT change_id) {matched}"),
                params![account, filter, start, end],
                |r| r.get(0),
            )
            .map_err(sql)?;
        let query = format!(
            "WITH page AS (
                SELECT change_id,created_at_us {matched} GROUP BY change_id
                ORDER BY created_at_us DESC,change_id DESC LIMIT ?5 OFFSET ?6)
            SELECT h.change_id,h.created_at_us,h.field,h.old_value,h.new_value
            FROM page JOIN account_change h ON h.account_id=?1 AND h.change_id=page.change_id
            ORDER BY page.created_at_us DESC,page.change_id DESC,h.id"
        );
        let mut stmt = c.prepare(&query).map_err(sql)?;
        let mut rows = stmt
            .query(params![account, filter, start, end, limit, skip])
            .map_err(sql)?;
        let mut groups = Vec::<Value>::new();
        while let Some(row) = rows.next().map_err(sql)? {
            let group: i64 = row.get(0).map_err(sql)?;
            if groups.last().is_none_or(|g| g["change_id"] != group) {
                groups.push(json!({"change_id":group,"created_at":time_us::read(row,1).map_err(sql)?,"items":[]}));
            }
            let field: String = row.get(2).map_err(sql)?;
            let hidden = hidden_field(&field);
            let old = public_value(hidden, row.get(3).map_err(sql)?)?;
            let new = public_value(hidden, row.get(4).map_err(sql)?)?;
            groups.last_mut().unwrap()["items"]
                .as_array_mut()
                .unwrap()
                .push(json!({"field":field,"old":old,"new":new}));
        }
        fill_context(c, account, &mut groups)?;
        json_bytes(&json!({"count":count,"data":groups}))
    })
}
