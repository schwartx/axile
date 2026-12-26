//! Public target projection from one frozen bundle.

use serde_json::{json, Map, Value};

use crate::error::AnalysisError;

fn fields(value: &Value) -> impl Iterator<Item = (&String, &Value)> {
    value.as_object().into_iter().flatten()
}

fn weights(value: &Value) -> Option<&Map<String, Value>> {
    let items = value.as_object()?;
    items
        .values()
        .all(|v| v.as_f64().is_some_and(f64::is_finite))
        .then_some(items)
}

fn mode(snapshot: &Value) -> &str {
    snapshot["target_mode"].as_str().unwrap_or("weight")
}

fn public(
    snapshot: &Value,
    normalized: Value,
    raw: Value,
    quantities: Value,
    sizing: Value,
) -> Value {
    let is_weight = mode(snapshot) == "weight";
    let mut view = json!({
        "weights": if is_weight && !normalized.is_null() { normalized.clone() } else { json!({}) },
        "target_mode": mode(snapshot),
        "raw_targets": snapshot["raw_weights"].as_object().cloned().unwrap_or_default(),
        "quantities": quantities,
        "strategy_weights": if is_weight { raw } else { Value::Null },
        "account_weights": if is_weight { normalized } else { Value::Null },
        "sizing": sizing,
        "calculated_at": snapshot["calculated_at"],
        "source": snapshot["source"],
        "execution_id": snapshot["execution_id"],
        "context_account_id": snapshot["account_id"],
    });
    for field in ["sizing_prices", "portfolio_closed_symbols"] {
        if let Some(value) = snapshot.get(field) {
            view[field] = value.clone();
        }
    }
    view
}

fn projection_number(value: &Value) -> Option<Value> {
    if value.is_null() {
        return Some(Value::Null);
    }
    let number = match value {
        Value::Bool(value) => f64::from(u8::from(*value)),
        Value::String(value) => value.trim().parse().ok()?,
        value => value.as_f64()?,
    };
    number.is_finite().then(|| json!(number))
}

pub(crate) fn conversion(value: &Value) -> Option<Value> {
    if value.is_null() {
        return Some(Value::Null);
    }
    let price_currency = value["price_currency"].as_str().filter(|v| !v.is_empty())?;
    let value_currency = value["value_currency"].as_str().filter(|v| !v.is_empty())?;
    let rate = value["rate"]
        .as_f64()
        .filter(|v| v.is_finite() && *v > 0.)?;
    let reference = value
        .get("reference")
        .map_or_else(|| Some(Map::new()), |v| v.as_object().cloned())?;
    Some(
        json!({"price_currency":price_currency,"value_currency":value_currency,"rate":rate,"reference":reference}),
    )
}

const NUMBER_FIELDS: &[&str] = &[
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

fn row(raw: &Value, kind: &str) -> Option<Value> {
    let sizing_mode = raw
        .get("sizing_mode")
        .map_or(Some("weight"), Value::as_str)?;
    let status = raw.get("status").map_or(Some("SIZED"), Value::as_str)?;
    let reason = raw["reason_code"].as_str()?;
    if (sizing_mode == "quantity") != (kind == "quantity") {
        return None;
    }
    let mut result = json!({
        "sizing_mode":sizing_mode,"status":status,"reason_code":reason,
        "value_conversion":conversion(&raw["value_conversion"])?
    });
    for field in NUMBER_FIELDS {
        result[*field] = projection_number(&raw[*field])?;
    }
    Some(result)
}

/// 用本次策略输入和定量结果补充展示字段，不改写存储事实。
pub fn sizing_weights(row: &mut Value, strategy: Option<f64>, precision: Option<f64>) {
    match row["sizing_mode"].as_str() {
        Some("quantity") => {
            for field in [
                "strategy_weight",
                "account_weight",
                "account_multiplier",
                "weight_precision",
            ] {
                row[field] = Value::Null;
            }
        }
        Some("weight") => {
            row["strategy_weight"] = json!(strategy);
            row["account_multiplier"] = json!(row["account_weight"]
                .as_f64()
                .zip(strategy.filter(|v| *v != 0.))
                .map(|(target, raw)| target / raw)
                .filter(|v| v.is_finite()));
            row["weight_precision"] = json!(precision);
        }
        _ => {}
    }
}

fn rows(
    evidence: &Value,
    kind: &str,
    strategy: &Map<String, Value>,
    targets: &Map<String, Value>,
) -> Map<String, Value> {
    let mut rows = Map::new();
    for (key, raw) in fields(&evidence["sizings"]) {
        let Some(mut row) = row(raw, kind) else {
            continue;
        };
        row["symbol"] = json!(key);
        // 风控可将非零目标置零，只有旧记录缺少实际定量权重时才回退到账户目标。
        row["account_weight"] = json!(raw["account_weight"]
            .as_f64()
            .or_else(|| targets.get(key)?.as_f64()));
        sizing_weights(
            &mut row,
            strategy.get(key).and_then(Value::as_f64),
            evidence["target_context"]["weight_precision"].as_f64(),
        );
        rows.insert(key.to_owned(), row);
    }
    rows
}

struct Sizing {
    status: &'static str,
    quantities: Option<Map<String, Value>>,
    rows: Map<String, Value>,
    incomplete: bool,
    inflight: bool,
}

fn sizing(
    snapshot: &Value,
    evidence: &Value,
    strategy: &Map<String, Value>,
    required: &Map<String, Value>,
) -> Sizing {
    let mut result = Sizing {
        status: if snapshot["source"] == "manual" || snapshot["execution_id"].is_null() {
            "pending_execution"
        } else {
            "unavailable"
        },
        quantities: None,
        rows: Map::new(),
        incomplete: false,
        inflight: false,
    };
    if snapshot["execution_id"].is_null() {
        return result;
    }
    if evidence["record_id"].is_null() {
        result.inflight = !evidence["input_id"].is_null()
            || evidence["artifact_versions"]["target_snapshot"]
                .as_i64()
                .is_some_and(|v| v >= 2);
        result.status = if result.inflight {
            "pending_execution"
        } else {
            "legacy"
        };
        return result;
    }
    result.rows = rows(evidence, mode(snapshot), strategy, required);
    let quantities: Map<String, Value> = result
        .rows
        .iter()
        .filter(|(_, row)| !row["target_quantity"].is_null() && row["status"] != "UNAVAILABLE")
        .map(|(key, row)| (key.clone(), row["target_quantity"].clone()))
        .collect();
    if result.rows.len() == quantities.len()
        && required.keys().all(|key| quantities.contains_key(key))
        && result.rows.len() == fields(&evidence["sizings"]).count()
    {
        result.status = "available";
        result.quantities = Some(quantities);
    } else {
        result.incomplete = required.keys().any(|key| {
            result
                .rows
                .get(key)
                .is_some_and(|row| row["target_quantity"].is_null())
        });
    }
    result
}

fn equal_targets(previous: &Value, snapshot: &Value, targets: &Map<String, Value>) -> bool {
    let Some(prior) = weights(&previous["normalized_weights"]) else {
        return false;
    };
    // 只比较归一后的权重会复用被风控清零的旧数量，或把不同的策略权重拼入旧证据。
    mode(previous) == mode(snapshot)
        && previous["sizing_policy_key"] == snapshot["sizing_policy_key"]
        && previous["raw_weights"] == snapshot["raw_weights"]
        && previous["portfolio_closed_symbols"] == snapshot["portfolio_closed_symbols"]
        && targets.len() == prior.len()
        && targets.iter().all(|(key, value)| {
            value
                .as_f64()
                .zip(prior.get(key).and_then(Value::as_f64))
                .is_some_and(|(a, b)| (a - b).abs() <= (1e-9 * a.abs().max(b.abs())).max(1e-12))
        })
}

pub(crate) fn empty() -> Value {
    public(
        &Value::Null,
        Value::Null,
        Value::Null,
        Value::Null,
        Value::Null,
    )
}

pub(crate) fn portfolio(snapshot: Option<Value>) -> Result<Value, AnalysisError> {
    let Some(snapshot) = snapshot else {
        return Ok(empty());
    };
    if weights(&snapshot["raw_weights"]).is_none() {
        return Err(AnalysisError::new("TARGET_INVALID", "组合目标快照权重无效"));
    }
    if !matches!(
        snapshot["source"].as_str(),
        Some("manual" | "execution" | "signal")
    ) {
        return Err(AnalysisError::new("TARGET_INVALID", "组合目标快照来源无效"));
    }
    if !matches!(mode(&snapshot), "weight" | "quantity") {
        return Err(AnalysisError::new("TARGET_INVALID", "组合目标快照口径无效"));
    }
    let mut view = public(
        &snapshot,
        Value::Null,
        Value::Null,
        Value::Null,
        Value::Null,
    );
    if mode(&snapshot) == "weight" {
        view["weights"] = view["raw_targets"].clone();
    }
    Ok(view)
}

pub(crate) fn account(bundle: &Value, broker_type: &str) -> Result<Value, AnalysisError> {
    project(
        &bundle["snapshot"],
        broker_type,
        || Ok(bundle["previous"].as_array().cloned().unwrap_or_default()),
        |id| Ok(bundle["executions"][id].clone()),
    )
}

pub(crate) fn project(
    snapshot: &Value,
    broker_type: &str,
    read_history: impl FnOnce() -> Result<Vec<Value>, AnalysisError>,
    mut read_sizing: impl FnMut(&str) -> Result<Value, AnalysisError>,
) -> Result<Value, AnalysisError> {
    if snapshot.is_null() {
        return Ok(empty());
    }
    if broker_type == crate::accounts::SIGNAL_BROKER && snapshot["signal_quantities"].is_object() {
        let targets = &snapshot["normalized_weights"];
        let quantities = if mode(snapshot) == "quantity" {
            targets
        } else {
            &snapshot["signal_quantities"]
        };
        let ready = weights(targets).is_some()
            && weights(quantities).is_some()
            && fields(targets).all(|(key, _)| quantities.get(key).is_some());
        return Ok(public(
            snapshot,
            targets.clone(),
            snapshot["raw_weights"].clone(),
            if ready {
                quantities.clone()
            } else {
                Value::Null
            },
            Value::Null,
        ));
    }
    let current = snapshot["execution_id"]
        .as_str()
        .map(&mut read_sizing)
        .transpose()?
        .unwrap_or(Value::Null);
    let normalized = weights(&snapshot["normalized_weights"]);
    let empty_raw = Map::new();
    let raw = if snapshot["raw_weights"].is_null() {
        Some(&empty_raw)
    } else {
        weights(&snapshot["raw_weights"])
    };
    let (Some(normalized), Some(raw)) = (normalized, raw) else {
        let mut view = empty();
        view["target_mode"] = json!(mode(snapshot));
        view["calculated_at"] = snapshot["calculated_at"].clone();
        view["sizing"] = json!({
            "status":"unavailable","rows":{}, "execution_id":snapshot["execution_id"],
            "calculated_at":snapshot["calculated_at"]
        });
        return Ok(view);
    };
    let mut projection = sizing(snapshot, &current, raw, normalized);
    let mut used_execution = &snapshot["execution_id"];
    let mut used_at = &snapshot["calculated_at"];
    let history;
    if projection.quantities.is_none() && !projection.inflight {
        history = if snapshot["sizing_policy_key"]
            .as_str()
            .is_some_and(|key| !key.is_empty())
        {
            read_history()?
        } else {
            Vec::new()
        };
        for prior in &history {
            if !equal_targets(prior, snapshot, normalized) {
                continue;
            }
            let evidence = prior["execution_id"]
                .as_str()
                .map(&mut read_sizing)
                .transpose()?
                .unwrap_or(Value::Null);
            let candidate = sizing(prior, &evidence, raw, normalized);
            if candidate.quantities.is_some() {
                projection = candidate;
                used_execution = &prior["execution_id"];
                used_at = &prior["calculated_at"];
                break;
            }
        }
        if projection.status == "unavailable" && !projection.incomplete {
            projection.status = "pending_execution";
        }
    }
    Ok(public(
        snapshot,
        Value::Object(normalized.clone()),
        Value::Object(raw.clone()),
        json!(projection.quantities),
        json!({
            "status":projection.status,"rows":projection.rows,"execution_id":used_execution,"calculated_at":used_at
        }),
    ))
}
