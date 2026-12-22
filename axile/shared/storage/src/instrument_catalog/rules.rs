//! 本地模拟按品种保存手工或柜台参数，沿用数据库旁的 JSON 文件。
use serde_json::{json, Value};
use std::{
    fs,
    io::{Error, ErrorKind, Result},
};

const FIELDS: [&str; 12] = [
    "volume_multiple",
    "tick",
    "long_ratio",
    "long_per_lot",
    "short_ratio",
    "short_per_lot",
    "open_ratio",
    "open_per_lot",
    "close_ratio",
    "close_per_lot",
    "close_today_ratio",
    "close_today_per_lot",
];

pub fn saved(path: &str) -> Result<Value> {
    let mut rows = json!({});
    let entries = match fs::read_dir(format!("{path}.product-rules")) {
        Ok(entries) => entries,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(rows),
        Err(e) => return Err(e),
    };
    for entry in entries {
        let path = entry?.path();
        if path.extension().is_some_and(|e| e == "json") {
            rows[path.file_stem().unwrap().to_string_lossy().as_ref()] =
                serde_json::from_slice(&fs::read(&path)?)?;
        }
    }
    Ok(rows)
}

pub fn save(
    path: &str,
    key: &str,
    mut values: Value,
    source: &str,
    sample: Option<&str>,
    updated: String,
) -> Result<Value> {
    let invalid = || Error::new(ErrorKind::InvalidInput, "请完整填写有效的品种参数");
    let fields = values.as_object_mut().ok_or_else(invalid)?;
    if sample.is_some() {
        fields.retain(|name, _| FIELDS.contains(&name.as_str()));
    }
    if fields.len() != FIELDS.len()
        || !FIELDS
            .iter()
            .all(|k| values[k].as_f64().is_some_and(f64::is_finite))
    {
        return Err(invalid());
    }
    let n = |key: &str| values[key].as_f64().unwrap();
    if n("volume_multiple") <= 0.
        || n("tick") <= 0.
        || FIELDS.iter().any(|k| n(k) < 0.)
        || n("long_ratio") + n("long_per_lot") <= 0.
        || n("short_ratio") + n("short_per_lot") <= 0.
    {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "乘数与价位须为正，多空两侧均须设置保证金，费率不得为负",
        ));
    }
    let row = json!({"values":values, "source":source, "sample":sample, "updated":updated});
    let folder = format!("{path}.product-rules");
    fs::create_dir_all(&folder)?;
    let mut out = tempfile::NamedTempFile::new_in(&folder)?;
    serde_json::to_writer(&mut out, &row)?;
    out.persist(format!("{folder}/{key}.json"))?;
    Ok(row)
}

pub fn parameters(path: &str, symbols: Vec<String>) -> Result<Value> {
    let snapshot = saved(path)?;
    let mut result = json!({});
    for symbol in symbols {
        let (exchange, contract) = symbol
            .split_once('.')
            .filter(|(prefix, _)| {
                axile_accounting::china_futures::products()
                    .any(|(venue, ..)| venue.eq_ignore_ascii_case(prefix))
            })
            .unwrap_or(("", &symbol));
        let (venue, product, _) = axile_accounting::futures::contract_prefix(contract)
            .and_then(|code| {
                axile_accounting::china_futures::local_product(code, &exchange.to_uppercase())
            })
            .filter(|(_, p, _)| p.bytes().all(|c| c.is_ascii_alphabetic()))
            .ok_or_else(|| {
                Error::new(
                    ErrorKind::InvalidInput,
                    format!("无法识别期货品种：{symbol}"),
                )
            })?;
        let key = format!("{venue}.{product}");
        let mut values = snapshot[&key]["values"]
            .as_object()
            .cloned()
            .ok_or_else(|| {
                Error::new(
                    ErrorKind::InvalidInput,
                    format!("{key} 缺少本地模拟参数，请先下载或手工填写"),
                )
            })?;
        values.insert("instrument_id".into(), json!(contract));
        result[symbol] = Value::Object(values);
    }
    Ok(result)
}
