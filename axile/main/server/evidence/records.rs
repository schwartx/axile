//! 分合约和顶层记录可能同时保存同一份柜台快照，按原生身份计笔数，按快照保留依据。

use std::collections::{HashMap, HashSet};

use axile_storage::server::evidence_json;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::{invalid, Result};

pub(super) fn array(value: &Value) -> &[Value] {
    value.as_array().map(Vec::as_slice).unwrap_or_default()
}

pub(super) fn present(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64() != Some(0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(value) => !value.is_empty(),
        Value::Object(value) => !value.is_empty(),
    }
}

pub(super) fn sorted_json(value: &Value) -> Result<String> {
    let mut sorted = value.clone();
    sorted.sort_all_objects();
    evidence_json(&sorted).map_err(|_| invalid("证据包含无法序列化的数据"))
}

// 布尔、空白、浮点和复合值不能充当原生标识。
fn identity_text(value: &Value) -> Option<String> {
    match value {
        Value::String(text) if !text.trim().is_empty() => Some(text.clone()),
        Value::Number(number) => {
            let raw = number.to_string();
            raw.trim_start_matches('-')
                .bytes()
                .all(|b| b.is_ascii_digit())
                .then(|| if raw == "-0" { "0".into() } else { raw })
        }
        _ => None,
    }
}

fn dimension(row: &Value, field: &str, native: &str) -> Option<String> {
    let extra = &row["extra"];
    [&row[field], &extra[field], &extra[native]]
        .into_iter()
        .find(|v| present(v))
        .and_then(identity_text)
}

type Identity = (String, String, Option<String>, Option<String>);

#[derive(Default)]
pub(super) struct RecordRows {
    pub(super) rows: Vec<Value>,
    pub(super) unidentified: usize,
    // 第一次观察的顺序和不同快照数量；摘要包含身份字段，无需再保存原生 extra。
    identities: HashMap<Identity, (usize, usize)>,
    snapshots: HashSet<[u8; 32]>,
}

impl RecordRows {
    pub(super) fn count(&self) -> usize {
        self.identities.len() + self.unidentified
    }

    pub(super) fn variants(&self, field: &str) -> Vec<Value> {
        let mut variants: Vec<_> = self
            .identities
            .iter()
            .filter(|(_, (_, count))| *count > 1)
            .collect();
        variants.sort_unstable_by_key(|(_, (index, _))| *index);
        variants.into_iter().map(|((symbol, id, exchange, day), (_, count))| {
            json!({"symbol":symbol,(field):id,"exchange_id":exchange,"trading_day":day,"snapshots":count})
        }).collect()
    }

    fn append(
        &mut self,
        raw: &Value,
        group: &str,
        field: &str,
        source: String,
        index: usize,
    ) -> Result<()> {
        let Some(mut data) = raw.as_object().cloned() else {
            return Ok(());
        };
        let symbol = identity_text(&raw["symbol"]).unwrap_or_else(|| group.to_owned());
        data.insert("symbol".into(), json!(symbol));
        // 导出路径只用于定位，不应把来自不同位置的同一快照判为变体。
        data.remove("source_path");
        data.remove("source_record_id");
        let mut row = Value::Object(data);
        let id = identity_text(&raw[field]);
        if let Some(record_id) = id.as_ref().filter(|_| !symbol.is_empty()) {
            let digest = Sha256::digest(sorted_json(&row)?);
            if !self.snapshots.insert(digest.into()) {
                return Ok(());
            }
            let identity = (
                symbol,
                record_id.clone(),
                dimension(&row, "exchange_id", "ExchangeID"),
                dimension(&row, "trading_day", "TradingDay"),
            );
            self.identities
                .entry(identity)
                .or_insert((self.rows.len(), 0))
                .1 += 1;
        } else {
            self.unidentified += 1;
        }
        row["source_path"] = Value::String(source);
        row["source_record_id"] = if id.is_some() {
            raw[field].clone()
        } else {
            json!(index)
        };
        self.rows.push(row);
        Ok(())
    }
}

pub(super) fn normalize(result: &Value, source: &str) -> Result<(RecordRows, RecordRows)> {
    let (mut orders, mut trades) = (RecordRows::default(), RecordRows::default());
    let mut collect = |data: &Value, fallback: &str, path: &str| -> Result<()> {
        let symbol = identity_text(&data["symbol"]).unwrap_or_else(|| fallback.to_owned());
        for (name, field, records) in [
            ("orders", "order_id", &mut orders),
            ("trades", "trade_id", &mut trades),
        ] {
            for (index, raw) in array(&data[name]).iter().enumerate() {
                records.append(raw, &symbol, field, format!("{path}/{name}/{index}"), index)?;
            }
        }
        Ok(())
    };
    if let Some(symbols) = result["symbol_results"].as_object() {
        for (key, data) in symbols {
            let token = key.replace('~', "~0").replace('/', "~1");
            let symbol = if key.trim().is_empty() { "" } else { key };
            collect(data, symbol, &format!("{source}/symbol_results/{token}"))?;
        }
    }
    collect(result, "", source)?;
    Ok((orders, trades))
}
