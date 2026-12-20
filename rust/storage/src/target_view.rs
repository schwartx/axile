//! Public target projection from one frozen bundle.

use std::collections::{BTreeSet, HashMap};

use serde_json::{json, Map, Value};

use crate::error::AnalysisError;

pub(crate) type Canonicalize<'a> =
    dyn Fn(&str, Vec<String>) -> Result<HashMap<String, String>, AnalysisError> + 'a;

fn fields(value: &Value) -> impl Iterator<Item = (&String, &Value)> {
    value.as_object().into_iter().flatten()
}

fn valid_targets(value: &Value) -> bool {
    value.is_object() && fields(value).all(|(_, v)| v.as_f64().is_some_and(f64::is_finite))
}

fn extend_aliases<'a>(
    aliases: &mut HashMap<String, String>,
    channel: &str,
    canonicalize: Option<&Canonicalize<'_>>,
    keys: impl Iterator<Item = &'a String>,
) -> Result<(), AnalysisError> {
    let Some(canonicalize) = canonicalize else {
        return Ok(());
    };
    let missing: BTreeSet<_> = keys
        .filter(|key| !aliases.contains_key(*key))
        .cloned()
        .collect();
    if !missing.is_empty() {
        aliases.extend(canonicalize(channel, missing.into_iter().collect())?);
    }
    Ok(())
}

fn sizing_keys<'a>(snapshot: &'a Value, evidence: &'a Value) -> impl Iterator<Item = &'a String> {
    ["raw_weights", "normalized_weights"]
        .into_iter()
        .flat_map(|name| fields(&snapshot[name]).map(|(key, _)| key))
        .chain(fields(&evidence["sizings"]).map(|(key, _)| key))
}

fn symbol<'a>(aliases: &'a HashMap<String, String>, name: &'a str) -> &'a str {
    aliases.get(name).map_or(name, String::as_str)
}

fn weights(value: &Value, aliases: &HashMap<String, String>) -> Option<Map<String, Value>> {
    let mut result = Map::new();
    for (key, number) in value.as_object()? {
        let weight = number.as_f64()?;
        if !weight.is_finite() {
            return None;
        }
        let previous = result.insert(symbol(aliases, key).to_owned(), number.clone());
        if previous.is_some_and(|other| other.as_f64() != Some(weight)) {
            return None;
        }
    }
    Some(result)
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

fn rows(
    evidence: &Value,
    kind: &str,
    aliases: &HashMap<String, String>,
    strategy: &Map<String, Value>,
    targets: &Map<String, Value>,
) -> Map<String, Value> {
    let mut rows = Map::new();
    for (key, raw) in fields(&evidence["sizings"]) {
        let Some(mut row) = row(raw, kind) else {
            continue;
        };
        let key = symbol(aliases, key);
        row["symbol"] = json!(key);
        if kind == "quantity" {
            for field in [
                "strategy_weight",
                "account_weight",
                "account_multiplier",
                "weight_precision",
            ] {
                row[field] = Value::Null;
            }
        } else {
            row["strategy_weight"] = strategy.get(key).cloned().unwrap_or(Value::Null);
            row["account_weight"] = targets.get(key).unwrap_or(&raw["account_weight"]).clone();
            row["account_multiplier"] = json!(targets
                .get(key)
                .and_then(Value::as_f64)
                .zip(
                    strategy
                        .get(key)
                        .and_then(Value::as_f64)
                        .filter(|v| *v != 0.)
                )
                .map(|(target, raw)| target / raw));
            row["weight_precision"] = evidence["target_context"]["weight_precision"].clone();
        }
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
    aliases: &HashMap<String, String>,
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
    result.rows = rows(evidence, mode(snapshot), aliases, strategy, required);
    let quantities: Map<String, Value> = result
        .rows
        .iter()
        .filter(|(_, row)| !row["target_quantity"].is_null() && row["status"] != "UNAVAILABLE")
        .map(|(key, row)| (key.clone(), row["target_quantity"].clone()))
        .collect();
    if result.rows.len() == quantities.len()
        && required.keys().all(|key| quantities.contains_key(key))
        && fields(&evidence["sizings"])
            .all(|(key, _)| result.rows.contains_key(symbol(aliases, key)))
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

fn equal_targets(
    previous: &Value,
    mode_name: &str,
    targets: &Map<String, Value>,
    aliases: &HashMap<String, String>,
) -> bool {
    let Some(prior) = weights(&previous["normalized_weights"], aliases) else {
        return false;
    };
    mode(previous) == mode_name
        && targets.len() == prior.len()
        && targets.iter().all(|(key, value)| {
            value
                .as_f64()
                .zip(prior.get(key).and_then(Value::as_f64))
                .is_some_and(|(a, b)| (a - b).abs() <= (1e-9 * a.abs().max(b.abs())).max(1e-12))
        })
}

fn empty() -> Value {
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
    match &snapshot["raw_weights"] {
        Value::Object(weights) if weights.values().all(Value::is_number) => {}
        Value::Null | Value::Bool(false) => {}
        Value::String(value) if value.is_empty() => {}
        Value::Array(value) if value.is_empty() => {}
        Value::Number(value) if value.as_f64() == Some(0.0) => {}
        _ => return Err(AnalysisError::new("TARGET_INVALID", "组合目标快照权重无效")),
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

pub(crate) fn account(
    bundle: &Value,
    channel: &str,
    canonicalize: Option<&Canonicalize<'_>>,
) -> Result<Value, AnalysisError> {
    project(
        &bundle["snapshot"],
        channel,
        canonicalize,
        || Ok(bundle["previous"].as_array().cloned().unwrap_or_default()),
        |id| Ok(bundle["executions"][id].clone()),
    )
}

pub(crate) fn project(
    snapshot: &Value,
    channel: &str,
    canonicalize: Option<&Canonicalize<'_>>,
    read_history: impl FnOnce() -> Result<Vec<Value>, AnalysisError>,
    mut read_sizing: impl FnMut(&str) -> Result<Value, AnalysisError>,
) -> Result<Value, AnalysisError> {
    if snapshot.is_null() {
        return Ok(empty());
    }
    if channel == crate::accounts::SIGNAL_CHANNEL && snapshot["signal_quantities"].is_object() {
        let targets = &snapshot["normalized_weights"];
        let quantities = if mode(snapshot) == "quantity" {
            targets
        } else {
            &snapshot["signal_quantities"]
        };
        let ready = valid_targets(targets)
            && valid_targets(quantities)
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
    let mut aliases = HashMap::new();
    extend_aliases(
        &mut aliases,
        channel,
        canonicalize,
        sizing_keys(snapshot, &current),
    )?;
    let normalized = weights(&snapshot["normalized_weights"], &aliases);
    let raw = if snapshot["raw_weights"].is_null() {
        Some(Map::new())
    } else {
        weights(&snapshot["raw_weights"], &aliases)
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
    let mut projection = sizing(snapshot, &current, &aliases, &raw, &normalized);
    let mut used_execution = &snapshot["execution_id"];
    let mut used_at = &snapshot["calculated_at"];
    let history;
    if projection.quantities.is_none() && !projection.inflight {
        history = read_history()?;
        extend_aliases(
            &mut aliases,
            channel,
            canonicalize,
            history
                .iter()
                .flat_map(|prior| fields(&prior["normalized_weights"]).map(|(key, _)| key)),
        )?;
        for prior in &history {
            if !equal_targets(prior, mode(snapshot), &normalized, &aliases) {
                continue;
            }
            let evidence = prior["execution_id"]
                .as_str()
                .map(&mut read_sizing)
                .transpose()?
                .unwrap_or(Value::Null);
            extend_aliases(
                &mut aliases,
                channel,
                canonicalize,
                sizing_keys(prior, &evidence),
            )?;
            let candidate = sizing(prior, &evidence, &aliases, &raw, &normalized);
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
        Value::Object(normalized),
        Value::Object(raw),
        json!(projection.quantities),
        json!({
            "status":projection.status,"rows":projection.rows,"execution_id":used_execution,"calculated_at":used_at
        }),
    ))
}
