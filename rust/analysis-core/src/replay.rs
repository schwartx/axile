//! Fixed-slot replay folds. Source references survive; histories and proof member sets do not.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
#[path = "replay_derive.rs"]
mod derive;
pub use derive::Derivation;

pub const SLOTS: usize = 8;
pub const DEPENDENCY_SLOTS: usize = 128;
const FIELDS: &[&str] = &[
    "symbol",
    "order_id",
    "command_id",
    "execution_id",
    "origin",
    "operation",
    "phase",
    "success",
    "accepted",
    "status",
    "terminal",
    "price",
    "quantity",
    "filled_quantity",
    "remaining_quantity",
    "average_price",
    "direction",
    "position_side",
    "offset",
    "order_type",
    "confirmed_book",
    "on_book",
    "source",
    "source_seq",
    "identity_quality",
    "trade_key",
    "today_quantity",
    "yesterday_quantity",
    "available_quantity",
    "frozen_quantity",
    "sync_generation",
    "synchronized",
    "connected",
    "ready",
    "available",
    "book_valid",
    "valid_until_us",
    "reason",
];
const PHYSICAL: &[&str] = &[
    "symbol",
    "price",
    "quantity",
    "direction",
    "position_side",
    "offset",
    "order_id",
];
const POSITION_FIELDS: &[&str] = &[
    "quantity",
    "today_quantity",
    "yesterday_quantity",
    "available_quantity",
    "frozen_quantity",
];

fn known(data: &Value, field: &str) -> bool {
    let numeric = matches!(
        field,
        "price"
            | "quantity"
            | "filled_quantity"
            | "remaining_quantity"
            | "average_price"
            | "today_quantity"
            | "yesterday_quantity"
            | "available_quantity"
            | "frozen_quantity"
    );
    !data[field].is_null()
        && (!numeric || data[field].as_f64().is_some_and(f64::is_finite))
        && !matches!(
            data["field_quality"][field].as_str(),
            Some("missing" | "invalid")
        )
}
fn number(data: &Value, field: &str) -> Option<f64> {
    known(data, field)
        .then(|| data[field].as_f64())
        .flatten()
        .filter(|n| n.is_finite())
}
pub(crate) fn connection_unavailable(data: &Value) -> bool {
    ["connected", "ready", "available", "synchronized"]
        .iter()
        .any(|field| {
            data[*field] == false
                || data["field_quality"]
                    .get(*field)
                    .is_some_and(|quality| quality != "known")
        })
}
fn text<'a>(data: &'a Value, field: &str) -> Option<&'a str> {
    known(data, field).then(|| data[field].as_str()).flatten()
}
fn lower(data: &Value, field: &str) -> Option<String> {
    text(data, field).map(str::to_ascii_lowercase)
}
fn equal(field: &str, a: &Value, b: &Value) -> bool {
    if matches!(field, "direction" | "position_side" | "offset") {
        a.as_str()
            .zip(b.as_str())
            .is_some_and(|(a, b)| a.eq_ignore_ascii_case(b))
    } else if a.is_number() && b.is_number() {
        a.as_f64() == b.as_f64()
    } else {
        a == b
    }
}
fn merge(target: &mut Value, incoming: &Value, trade: bool) -> Result<(), String> {
    for field in FIELDS {
        let value = incoming.get(*field);
        let quality = incoming["field_quality"].get(*field);
        if trade && known(target, field) && (value.is_none() || !known(incoming, field)) {
            continue;
        }
        if let Some(value) = value.filter(|v| !v.is_null() || target.get(*field).is_none()) {
            if !value.is_null() && !value.is_boolean() && !value.is_number() && !value.is_string() {
                return Err("REPLAY_FIELD_TYPE".into());
            }
            if value.as_str().is_some_and(|s| s.len() > 4096) {
                return Err("REPLAY_FIELD_BUDGET".into());
            }
            target[*field] = value.clone();
        }
        if let Some(quality) = quality {
            if !matches!(quality.as_str(), Some("known" | "missing" | "invalid")) {
                return Err("REPLAY_FIELD_QUALITY".into());
            }
            target["field_quality"][*field] = quality.clone();
        }
    }
    Ok(())
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Subject {
    pub id: u64,
    pub kind: String,
    pub key: String,
    #[serde(default)]
    pub aux: Value,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Fold {
    pub subject: Subject,
    data: Value,
    first_seq: u64,
    #[serde(default)]
    first_time: u64,
    seq: u64,
    time: u64,
    fact_seq: u64,
    conflict: bool,
    owner_conflict: bool,
    generation: Option<u64>,
    global_generation: u64,
    set_revision: u64,
    set_seq: u64,
    account_set_revision: u64,
    account_set_seq: u64,
    #[serde(default)]
    account_set_generation: u64,
    change_seq: u64,
    fill_start: bool,
    proofs: Value,
    owner_seq: u64,
    resolved_seq: u64,
    #[serde(default)]
    history: Vec<Value>,
}

impl Fold {
    pub fn new(subject: Subject) -> Result<Self, String> {
        if subject.key.len() > 4096
            || !matches!(
                subject.kind.as_str(),
                "trade"
                    | "weak_trade"
                    | "market_trade"
                    | "weak_market_trade"
                    | "command"
                    | "order"
                    | "position"
                    | "execution"
            )
        {
            return Err("REPLAY_SUBJECT".into());
        }
        if !subject.aux.is_null() && subject.aux.to_string().len() > 32 * 1024 {
            return Err("REPLAY_SUBJECT_BUDGET".into());
        }
        Ok(Self {
            subject,
            data: json!({"field_quality":{}}),
            first_seq: 0,
            first_time: 0,
            seq: 0,
            time: 0,
            fact_seq: 0,
            conflict: false,
            owner_conflict: false,
            generation: None,
            global_generation: 0,
            set_revision: 0,
            set_seq: 0,
            account_set_revision: 0,
            account_set_seq: 0,
            account_set_generation: 0,
            change_seq: 0,
            fill_start: false,
            proofs: json!({}),
            owner_seq: 0,
            resolved_seq: 0,
            history: Vec::new(),
        })
    }
    pub fn version(&mut self, generation: u64) {
        self.global_generation = self.global_generation.max(generation);
    }
    fn identity(&self) -> Option<(String, String)> {
        let value: Value = serde_json::from_str(&self.subject.key).ok()?;
        Some((value[0].as_str()?.into(), value[1].as_str()?.into()))
    }
    fn matches(&self, data: &Value, seq: u64, row: i64) -> bool {
        match self.subject.kind.as_str() {
            "trade" | "market_trade" => {
                data["identity_quality"] == "stable"
                    && data["trade_key"].as_str() == Some(self.subject.key.as_str())
            }
            "weak_trade" | "weak_market_trade" => {
                self.subject.key.parse::<u64>().ok().is_some_and(|initial| {
                    initial == seq || data["related_capture_seq"].as_u64() == Some(initial)
                })
            }
            "command" => {
                data["command_id"]
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("observation:{seq}"))
                    == self.subject.key
            }
            "execution" => data["execution_id"].as_str() == Some(self.subject.key.as_str()),
            "order" => self.identity().is_some_and(|(symbol, id)| {
                data["symbol"] == symbol
                    && data["order_id"]
                        .as_str()
                        .map(str::to_owned)
                        .unwrap_or_else(|| format!("observation:{seq}:{row}"))
                        == id
            }),
            "position" => self.identity().is_some_and(|(symbol, side)| {
                data["symbol"] == symbol
                    && data["position_side"]
                        .as_str()
                        .map(str::to_ascii_lowercase)
                        .unwrap_or_else(|| format!("observation:{seq}:{row}"))
                        == side
            }),
            _ => false,
        }
    }
    fn applies_scope(&self, data: &Value) -> bool {
        let Some((symbol, _)) = self.identity() else {
            return false;
        };
        data["scope"]["kind"] == "account"
            || data["scope"]["symbols"]
                .as_array()
                .or_else(|| data["scope"].as_array())
                .is_some_and(|items| items.iter().any(|s| s == &symbol || s == "*"))
            || data["symbol"] == symbol
    }
    fn generation(&mut self, data: &Value) -> bool {
        let generation = data["sync_generation"].as_u64();
        if generation
            .zip(self.generation)
            .is_some_and(|(new, old)| new < old)
        {
            return false;
        }
        if generation.is_some_and(|new| self.generation.is_none_or(|old| new > old)) {
            self.generation = generation;
            self.set_revision = 0;
            self.set_seq = 0;
            self.data["confirmed_book"] = json!(false);
            self.data["confirmation_state"] = json!("awaiting_sync");
        }
        true
    }
    fn query(&self, data: &Value, seq: u64, recording: &str) -> Option<(u64, u64, u64)> {
        let basis = &data["query_basis"];
        let start = basis["start_seq"].as_u64()?;
        let revision = basis["request_revision"].as_u64()?;
        let generation = data["sync_generation"].as_u64()?;
        (basis["recording_id"] == recording && start < seq && revision > 0)
            .then_some((generation, start, revision))
    }
    fn trade_change(&self, seq: u64) -> Option<u64> {
        self.subject.aux["trade_fences"]
            .as_array()?
            .iter()
            .find(|v| v["seq"].as_u64() == Some(seq))?["last_fact_seq"]
            .as_u64()
    }
    fn order_row(
        &mut self,
        data: &Value,
        seq: u64,
        time: u64,
        authority: bool,
    ) -> Result<(), String> {
        let previous = self.data.clone();
        merge(&mut self.data, data, false)?;
        let terminal = |d: &Value| {
            d["terminal"] == true
                || matches!(
                    lower(d, "status").as_deref(),
                    Some("filled" | "canceled" | "cancelled" | "rejected" | "expired")
                )
        };
        if terminal(&previous) && !terminal(data) {
            for name in ["status", "remaining_quantity", "confirmed_book"] {
                if let Some(v) = previous.get(name) {
                    self.data[name] = v.clone();
                }
            }
        }
        if number(&previous, "filled_quantity")
            .zip(number(data, "filled_quantity"))
            .is_some_and(|(a, b)| b < a)
        {
            for name in ["status", "filled_quantity", "remaining_quantity"] {
                if let Some(v) = previous.get(name) {
                    self.data[name] = v.clone();
                }
            }
        }
        if let Some(filled) = number(data, "filled_quantity") {
            if number(&previous, "filled_quantity").is_none_or(|old| filled >= old) {
                self.data["observed_filled_quantity"] = json!(filled);
                self.fill_start |= filled == 0.0;
            }
        }
        if let Some(remaining) = number(data, "remaining_quantity") {
            self.data["observed_remaining_quantity"] = json!(remaining);
        }
        let confirmed = authority
            && !terminal(&self.data)
            && if data.get("confirmed_book").is_some() {
                known(data, "confirmed_book") && data["confirmed_book"] == true
            } else {
                previous["confirmed_book"] == true
            };
        self.data["confirmed_book"] = json!(confirmed);
        self.data["confirmation_state"] = json!(if terminal(&self.data) {
            "terminal"
        } else if confirmed {
            "confirmed"
        } else {
            "unknown"
        });
        self.observed(seq, time);
        Ok(())
    }
    fn observed(&mut self, seq: u64, time: u64) {
        if self.first_seq == 0 {
            self.first_seq = seq;
            self.first_time = time;
        }
        self.seq = seq;
        self.time = time;
        if self.subject.kind == "order" {
            // Display samples are bounded; exact intervening states are rebuilt on navigation.
            if self.history.len() == 16 {
                self.history = self.history.iter().step_by(2).cloned().collect();
            }
            self.history.push(json!({"time_us":time,"capture_seq":seq,"price":number(&self.data,"price"),"quantity":number(&self.data,"quantity"),"filled_quantity":number(&self.data,"observed_filled_quantity")}));
        }
    }
    pub fn apply(&mut self, event: &Value, recording: &str) -> Result<(), String> {
        self.apply_cached(event, recording, &Value::Null)
    }
    fn apply_cached(
        &mut self,
        event: &Value,
        recording: &str,
        proofs: &Value,
    ) -> Result<(), String> {
        self.apply_source(event, recording, proofs, false)
    }
    fn apply_source(
        &mut self,
        event: &Value,
        recording: &str,
        proofs: &Value,
        linked: bool,
    ) -> Result<(), String> {
        let seq = event["capture_seq"]
            .as_u64()
            .ok_or("REPLAY_EVENT_SEQUENCE")?;
        let time = event["time_us"].as_u64().ok_or("REPLAY_EVENT_TIME")?;
        let topic = event["topic"].as_str().ok_or("REPLAY_EVENT_TOPIC")?;
        let data = &event["data"];
        if self.subject.kind == "position"
            && matches!(topic, "/connection" | "/capture")
            && (self.applies_scope(data) || data["scope"].is_null() && data["symbol"].is_null())
        {
            let mut interrupted = false;
            if topic == "/connection" {
                if let Some(generation) = data["sync_generation"].as_u64() {
                    if self.generation.is_some_and(|old| generation < old) {
                        return Ok(());
                    }
                    interrupted = self.first_seq > 0 && self.generation != Some(generation);
                    self.generation = Some(generation);
                }
                interrupted |= connection_unavailable(data);
            } else {
                interrupted = data["boundary"] != "start"
                    && data["streams"]
                        .as_array()
                        .is_some_and(|a| a.iter().any(|s| s == "/trade"));
            }
            // Reconnection cannot prove what happened during the missing interval.
            if interrupted {
                self.proofs = json!({});
            }
            return Ok(());
        }
        if self.subject.kind == "order"
            && topic == "/connection"
            && self.applies_scope(data)
            && self.generation(data)
        {
            if connection_unavailable(data) {
                self.data["confirmed_book"] = json!(false);
                self.data["confirmation_state"] = json!("connection_unavailable");
            }
            return Ok(());
        }
        if self.subject.kind == "order" && topic == "/order_set" {
            return self.order_set(data, seq, time, recording);
        }
        if self.subject.kind == "position" && topic == "/account_observation" {
            return self.position(data, seq, time, proofs);
        }
        let expected = match self.subject.kind.as_str() {
            "trade" | "weak_trade" => "/trade",
            "market_trade" | "weak_market_trade" => "/market_trade/",
            "command" => "/command",
            "order" => "/order",
            "execution" => "/execution",
            _ => "",
        };
        if !(topic == expected || expected == "/market_trade/" && topic.starts_with(expected))
            || !linked && !self.matches(data, seq, -1)
        {
            return Ok(());
        }
        if self.subject.kind == "order" {
            if data.get("query_basis").is_some() {
                let Some((generation, start, _)) = self.query(data, seq, recording) else {
                    return Ok(());
                };
                let Some(trade_change) = self.trade_change(seq) else {
                    self.data["confirmed_book"] = json!(false);
                    self.data["confirmation_state"] = json!("dependencies_pending");
                    return Ok(());
                };
                if self.change_seq.max(trade_change) > start
                    || self.set_seq > start
                    || self.account_set_seq > start
                    || self.generation.is_some_and(|g| g > generation)
                {
                    return Ok(());
                }
            }
            if !self.generation(data) {
                return Ok(());
            }
            if data["sync_generation"].is_null() && self.first_seq > 0 {
                self.data["confirmed_book"] = json!(false);
                return Ok(());
            }
            self.order_row(data, seq, time, data["sync_generation"].is_u64())?;
            self.change_seq = seq;
        } else if self.subject.kind.contains("trade") {
            if self.subject.kind.starts_with("weak_")
                && data["identity_quality"] == "stable"
                && text(data, "trade_key").is_some()
            {
                self.resolved_seq = seq;
                return Ok(());
            }
            let previous = self.data.clone();
            merge(&mut self.data, data, true)?;
            for field in PHYSICAL {
                if known(&previous, field)
                    && known(data, field)
                    && !equal(field, &previous[*field], &data[*field])
                {
                    self.conflict = true;
                    self.data[*field] = previous[*field].clone();
                }
            }
            if known(&previous, "execution_id")
                && known(data, "execution_id")
                && previous["execution_id"] != data["execution_id"]
            {
                self.owner_conflict = true;
            }
            if self.fact_seq == 0
                || self.conflict
                    && PHYSICAL.iter().any(|f| {
                        known(data, f) && known(&previous, f) && !equal(f, &previous[*f], &data[*f])
                    })
                || PHYSICAL.iter().any(|f| {
                    known(&previous, f) != known(&self.data, f)
                        || known(&self.data, f) && !equal(f, &previous[*f], &self.data[*f])
                })
            {
                self.fact_seq = seq;
            }
            self.observed(seq, time);
        } else {
            if self.subject.kind == "command" && self.first_seq > 0 {
                for field in ["operation", "order_id", "symbol", "execution_id"] {
                    if known(&self.data, field)
                        && known(data, field)
                        && !equal(field, &self.data[field], &data[field])
                    {
                        self.owner_conflict = true;
                    }
                }
            }
            merge(&mut self.data, data, false)?;
            if self.subject.kind == "command"
                && self.owner_seq == 0
                && lower(&self.data, "operation").as_deref() == Some("place_order")
                && text(&self.data, "execution_id").is_some()
                && text(&self.data, "order_id").is_some()
                && text(&self.data, "symbol").is_some()
            {
                self.owner_seq = seq;
            }
            if self.subject.kind == "execution"
                && matches!(lower(data, "phase").as_deref(), Some("start" | "started"))
            {
                self.data["start_observed"] = json!(true);
            }
            self.observed(seq, time);
        }
        Ok(())
    }
    fn order_set(
        &mut self,
        data: &Value,
        seq: u64,
        time: u64,
        recording: &str,
    ) -> Result<(), String> {
        let Some((generation, start, revision)) = self.query(data, seq, recording) else {
            return Ok(());
        };
        let Some(rows) = data["orders"].as_array() else {
            return Err("REPLAY_ORDER_SET".into());
        };
        if data["scope_complete"] != true
            || data["synchronized"] != true
            || rows
                .iter()
                .any(|r| r["order_id"].as_str().is_none() || r["symbol"].as_str().is_none())
        {
            return Ok(());
        }
        let account = data["scope"]["kind"] == "account"
            || data["scope"]
                .as_array()
                .or_else(|| data["scope"]["symbols"].as_array())
                .is_some_and(|a| a.iter().any(|s| s == "*"));
        if generation < self.generation.unwrap_or(0) {
            return Ok(());
        }
        if account
            && generation >= self.global_generation
            && (generation > self.account_set_generation || revision > self.account_set_revision)
        {
            self.account_set_generation = generation;
            self.account_set_revision = revision;
            self.account_set_seq = seq;
        }
        if !self.applies_scope(data)
            || self.subject.aux["symbol_first_seq"]
                .as_u64()
                .is_some_and(|first| first > seq)
        {
            return Ok(());
        }
        if self.generation == Some(generation) && revision <= self.set_revision {
            return Ok(());
        }
        self.generation(data);
        let Some(facts) = self.trade_change(seq) else {
            self.data["confirmed_book"] = json!(false);
            self.data["confirmation_state"] = json!("dependencies_pending");
            return Ok(());
        };
        if self.change_seq.max(facts) <= start {
            if let Some(row) = rows.iter().find(|r| self.matches(r, seq, -1)) {
                self.order_row(row, seq, time, true)?;
            } else if self.first_seq > 0 {
                self.data["confirmed_book"] = json!(false);
                self.data["confirmation_state"] = json!("absent");
            }
        }
        self.set_revision = revision;
        self.set_seq = seq;
        Ok(())
    }
    fn position(
        &mut self,
        data: &Value,
        seq: u64,
        time: u64,
        proofs: &Value,
    ) -> Result<(), String> {
        if !self.applies_scope(data) {
            return Ok(());
        }
        let rows = data["positions"].as_array().ok_or("REPLAY_POSITION_ROWS")?;
        if let Some((row, item)) = rows
            .iter()
            .enumerate()
            .find(|(row, item)| self.matches(item, seq, *row as i64))
        {
            merge(&mut self.data, item, false)?;
            let (basis, path) = if let Some(basis) = item.get("position_basis") {
                (basis, row as i64)
            } else {
                (&data["position_basis"], -1)
            };
            let descriptor = proofs
                .get(path.to_string())
                .cloned()
                .unwrap_or_else(|| proof_descriptor(basis, seq, path));
            for field in POSITION_FIELDS {
                if item.get(*field).is_some_and(|value| !value.is_null())
                    || item["field_quality"].get(*field).is_some()
                {
                    self.proofs[*field] = descriptor.clone();
                }
            }
            self.data["observation_kind"] = json!("observed");
            self.observed(seq, time);
        } else if data["scope_complete"] == true && self.first_seq > 0 {
            let descriptor = proofs
                .get("-1")
                .cloned()
                .unwrap_or_else(|| proof_descriptor(&data["position_basis"], seq, -1));
            for field in POSITION_FIELDS {
                if self.data.get(*field).is_some() {
                    self.data[*field] = json!(0);
                    self.data["field_quality"][*field] = json!("known");
                }
            }
            for field in POSITION_FIELDS {
                if self.data.get(*field).is_some() {
                    self.proofs[*field] = descriptor.clone();
                }
            }
            self.data["observation_kind"] = json!("absent_in_complete_scope");
            self.observed(seq, time);
        }
        Ok(())
    }
    pub fn result(&self) -> Value {
        let mut data = self.data.clone();
        for field in FIELDS {
            if data.get(*field).is_some() && !known(&data, field) {
                data[*field] = Value::Null;
            }
        }
        let owner_conflict = self.owner_conflict || self.subject.aux["owner"]["conflict"] == true;
        if owner_conflict {
            data["execution_id"] = Value::Null;
        }
        if !known(&data, "execution_id")
            && !matches!(
                lower(&data, "origin").as_deref(),
                Some("manual" | "external")
            )
            && !owner_conflict
        {
            if let Some(owner) = self.subject.aux["owner"]["execution_id"].as_str() {
                data["execution_id"] = json!(owner);
                data["association_seq"] = self.subject.aux["owner"]["seq"].clone();
            }
        }
        if self.subject.kind == "order" {
            data["history"] = json!(self.history);
            let facts = &self.subject.aux["final_trades"];
            let quantity = facts["quantity"].as_f64();
            let filled = number(&data, "observed_filled_quantity")
                .or_else(|| number(&data, "filled_quantity"))
                .zip(quantity)
                .map(|(a, b)| a.max(b))
                .or(quantity.filter(|n| *n > 0.0));
            data["known_trade_quantity"] = quantity.map_or(Value::Null, |v| json!(v));
            data["filled_quantity"] = filled.map_or(Value::Null, |v| json!(v));
            let remaining = number(&data, "quantity")
                .zip(filled)
                .map(|(a, b)| a - b)
                .filter(|v| v.is_finite() && *v >= 0.0);
            data["remaining_quantity"] = if facts["complete"] == true {
                remaining.map_or_else(|| data["observed_remaining_quantity"].clone(), |v| json!(v))
            } else {
                Value::Null
            };
            data["remaining_quantity_complete"] =
                json!(facts["complete"] == true && self.fill_start && remaining.is_some());
            data["cancel_pending"] = json!(
                self.subject.aux["owner"]["cancel_pending"] == true
                    && data["terminal"] != true
                    && !matches!(
                        lower(&data, "status").as_deref(),
                        Some("filled" | "canceled" | "cancelled" | "rejected" | "expired")
                    )
            );
        }
        let valid = !self.conflict
            && number(&data, "quantity").is_some_and(|v| v > 0.0)
            && number(&data, "price")
                .is_some_and(|p| number(&data, "quantity").is_some_and(|q| (p * q).is_finite()));
        json!({"id":self.subject.id,"kind":self.subject.kind,"key":self.subject.key,"data":data,"first_seq":self.first_seq,"first_time_us":self.first_time,"observed_seq":self.seq,"time_us":self.time,"last_fact_seq":self.fact_seq,"conflict":self.conflict,"owner_conflict":owner_conflict,"valid":valid,"proofs":self.proofs,"owner_seq":self.owner_seq,"resolved_seq":self.resolved_seq})
    }
}

pub fn proof_descriptor(basis: &Value, seq: u64, row: i64) -> Value {
    let proof = &basis["proof"];
    let kind = proof["kind"]
        .as_str()
        .filter(|s| matches!(*s, "included_trade_keys" | "source_watermark"));
    let source = proof["source"]
        .as_str()
        .filter(|s| !s.is_empty() && s.len() <= 1024);
    let through = proof["through"]
        .as_u64()
        .filter(|n| *n <= 9_007_199_254_740_991);
    let valid = basis["status"] == "aligned"
        && match kind {
            Some("included_trade_keys") => {
                proof["complete"] == true
                    && proof["included_trade_keys"].as_array().is_some_and(|a| {
                        a.iter()
                            .all(|v| v.as_str().is_some_and(|s| !s.is_empty() && s.len() <= 4096))
                    })
            }
            Some("source_watermark") => source.is_some() && through.is_some(),
            _ => false,
        };
    json!({"seq":seq,"row":row,"valid":valid,"kind":kind,"source":source,"through":through,"members":proof["included_trade_keys"].as_array().map(Vec::len)})
}

#[derive(Deserialize)]
pub struct BatchRequest {
    pub recording: String,
    pub through_seq: u64,
    pub cutoff_seq: u64,
    pub subjects: Vec<Subject>,
    #[serde(default)]
    pub after_seq: u64,
    #[serde(default)]
    pub states: Vec<Fold>,
    #[serde(default)]
    pub cutoffs: Vec<u64>,
    #[serde(default)]
    pub orders: Vec<Value>,
}

pub struct Batch {
    request: BatchRequest,
    folds: Vec<Fold>,
    last_seq: u64,
    fences: Vec<Value>,
    next_cutoff: usize,
    state_sizes: Vec<usize>,
    state_bytes: usize,
    links_seq: u64,
    links: Vec<(u64, bool)>,
}

impl Batch {
    pub fn new(mut request: BatchRequest) -> Result<Self, String> {
        if request.recording.is_empty()
            || request.recording.len() > 128
            || request.subjects.len() > DEPENDENCY_SLOTS
            || request.subjects.len() > SLOTS
                && request.subjects.iter().any(|s| {
                    !matches!(
                        s.kind.as_str(),
                        "trade" | "weak_trade" | "command" | "market_trade" | "weak_market_trade"
                    )
                })
            || request.cutoff_seq > request.through_seq
            || request.after_seq > request.cutoff_seq
            || request.cutoffs.len() > 128
            || request.orders.len() > SLOTS
            || request.cutoffs.windows(2).any(|w| w[0] >= w[1])
            || request
                .cutoffs
                .last()
                .is_some_and(|s| *s > request.cutoff_seq)
        {
            return Err("REPLAY_BATCH_BUDGET".into());
        }
        for (i, subject) in request.subjects.iter().enumerate() {
            if subject.id == 0
                || request.subjects[..i]
                    .iter()
                    .any(|previous| previous.id == subject.id)
            {
                return Err("REPLAY_BATCH_IDENTITY".into());
            }
        }
        let mut folds = std::mem::take(&mut request.subjects)
            .into_iter()
            .map(Fold::new)
            .collect::<Result<Vec<_>, _>>()?;
        if !request.states.is_empty() {
            if request.states.len() != folds.len()
                || request.states.iter().zip(&folds).any(|(a, b)| {
                    a.subject.id != b.subject.id
                        || a.subject.key != b.subject.key
                        || a.subject.kind != b.subject.kind
                })
            {
                return Err("REPLAY_BATCH_RESUME".into());
            }
            for (old, new) in request.states.iter_mut().zip(&folds) {
                old.subject.aux = new.subject.aux.clone();
            }
            folds = std::mem::take(&mut request.states);
        }
        let state_sizes = if folds.len() > SLOTS {
            folds
                .iter()
                .map(|fold| {
                    serde_json::to_vec(fold)
                        .map(|v| v.len())
                        .map_err(|_| "REPLAY_BATCH_STATE".to_string())
                })
                .collect::<Result<Vec<_>, _>>()?
        } else {
            vec![0; folds.len()]
        };
        let state_bytes = state_sizes.iter().sum();
        if state_bytes > 256 * 1024 {
            return Err("REPLAY_BATCH_STATE_BUDGET".into());
        }
        Ok(Self {
            request,
            folds,
            last_seq: 0,
            fences: Vec::new(),
            next_cutoff: 0,
            state_sizes,
            state_bytes,
            links_seq: 0,
            links: Vec::new(),
        })
    }
    pub fn apply(&mut self, event: &Value) -> Result<(), String> {
        let seq = event["capture_seq"]
            .as_u64()
            .ok_or("REPLAY_EVENT_SEQUENCE")?;
        if event["schema_version"] != 2
            || event["recording_id"] != self.request.recording
            || seq == 0
            || seq <= self.last_seq
        {
            return Err("REPLAY_BATCH_SOURCE".into());
        }
        self.last_seq = seq;
        self.capture(seq.saturating_sub(1));
        if seq > self.request.cutoff_seq {
            return Ok(());
        }
        if seq <= self.request.after_seq {
            return Ok(());
        }
        if matches!(
            event["topic"].as_str(),
            Some("/connection" | "/order" | "/order_set")
        ) {
            if let Some(generation) = event["data"]["sync_generation"].as_u64() {
                for fold in &mut self.folds {
                    fold.version(generation);
                }
            }
        }
        let mut proofs = json!({});
        if event["topic"] == "/account_observation"
            && self.folds.iter().any(|f| f.subject.kind == "position")
        {
            proofs["-1"] = proof_descriptor(&event["data"]["position_basis"], seq, -1);
            if let Some(rows) = event["data"]["positions"].as_array() {
                for fold in &self.folds {
                    if fold.subject.kind != "position" {
                        continue;
                    }
                    if let Some((row, item)) = rows
                        .iter()
                        .enumerate()
                        .find(|(row, item)| fold.matches(item, seq, *row as i64))
                    {
                        if item.get("position_basis").is_some()
                            && proofs.get(row.to_string()).is_none()
                        {
                            proofs[row.to_string()] =
                                proof_descriptor(&item["position_basis"], seq, row as i64);
                        }
                    }
                }
            }
        }
        let wide = self.folds.len() > SLOTS;
        for (i, fold) in self.folds.iter_mut().enumerate() {
            let link = if self.links_seq == seq {
                self.links.iter().find(|(id, _)| *id == fold.subject.id)
            } else {
                None
            };
            if link.is_some_and(|(_, conflict)| *conflict) {
                fold.conflict = true;
            }
            fold.apply_source(event, &self.request.recording, &proofs, link.is_some())?;
            if wide && fold.seq == seq {
                let size = serde_json::to_vec(fold)
                    .map_err(|_| "REPLAY_BATCH_STATE")?
                    .len();
                self.state_bytes = self.state_bytes - self.state_sizes[i] + size;
                self.state_sizes[i] = size;
                if self.state_bytes > 256 * 1024 {
                    return Err("REPLAY_BATCH_STATE_BUDGET".into());
                }
            }
        }
        Ok(())
    }
    pub fn results(&self) -> Vec<Value> {
        self.folds.iter().map(Fold::result).collect()
    }
    pub fn links(&mut self, seq: u64, links: Vec<(u64, bool)>) -> Result<(), String> {
        if seq <= self.last_seq
            || links.len() > DEPENDENCY_SLOTS
            || links.iter().any(|(id, _)| {
                !self.folds.iter().any(|f| {
                    f.subject.id == *id
                        && matches!(f.subject.kind.as_str(), "trade" | "market_trade")
                })
            })
        {
            return Err("REPLAY_BATCH_LINKS".into());
        }
        self.links_seq = seq;
        self.links = links;
        Ok(())
    }
    fn capture(&mut self, through: u64) {
        while self.next_cutoff < self.request.cutoffs.len()
            && self.request.cutoffs[self.next_cutoff] <= through
        {
            let seq = self.request.cutoffs[self.next_cutoff];
            self.fences.push(json!({"seq":seq,"orders":derive::order_facts(&self.results(),&self.request.orders)}));
            self.next_cutoff += 1;
        }
    }
    pub fn fences(&mut self) -> Vec<Value> {
        self.capture(self.request.cutoff_seq);
        self.fences.clone()
    }
    pub fn states(&self) -> &[Fold] {
        &self.folds
    }
    pub fn version(&mut self, generation: u64) {
        for fold in &mut self.folds {
            fold.version(generation);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn event(seq: u64, topic: &str, data: Value) -> Value {
        json!({"schema_version":2,"recording_id":"R","capture_seq":seq,"time_us":seq,"topic":topic,"data":data})
    }
    fn fold(kind: &str, key: &str) -> Fold {
        Fold::new(Subject {
            id: 1,
            kind: kind.into(),
            key: key.into(),
            aux: Value::Null,
        })
        .unwrap()
    }
    #[test]
    fn trade_merge_conflict_and_physical_cursor_are_separate_from_owner() {
        let mut f = fold("trade", "T");
        let trade = json!({"trade_key":"T","identity_quality":"stable","quantity":2,"price":10});
        f.apply(&event(1, "/trade", trade), "R").unwrap();
        let owner = json!({
            "trade_key":"T","identity_quality":"stable","execution_id":"E",
            "quantity":99,"field_quality":{"quantity":"missing"}
        });
        f.apply(&event(2, "/trade", owner), "R").unwrap();
        assert_eq!(f.result()["last_fact_seq"], 1);
        assert_eq!(f.result()["data"]["quantity"], 2);
        assert_eq!(f.result()["data"]["execution_id"], "E");
        let conflict = json!({"trade_key":"T","identity_quality":"stable","quantity":4});
        f.apply(&event(3, "/trade", conflict), "R").unwrap();
        assert_eq!(f.result()["conflict"], true);
        assert_eq!(f.result()["valid"], false);
    }
    #[test]
    fn disconnected_position_keeps_its_baseline_but_requires_new_coverage() {
        let mut f = fold("position", r#"["S","long"]"#);
        let baseline = |quantity| {
            json!({
                "scope":{"kind":"account"},
                "positions":[{"symbol":"S","position_side":"long","quantity":quantity}],
                "position_basis":{"status":"aligned","proof":{"kind":"source_watermark","source":"B","through":9}}
            })
        };
        f.apply(&event(1, "/account_observation", baseline(4)), "R")
            .unwrap();
        for (seq, connected) in [(2, false), (3, true)] {
            let state =
                json!({"scope":{"kind":"account"},"connected":connected,"sync_generation":1});
            f.apply(&event(seq, "/connection", state), "R").unwrap();
        }
        let request = |target| json!({"mode":"position","targets":[target]});
        let invalid = Derivation::new(&request(f.result())).unwrap().results();
        assert_eq!(invalid[0]["baseline"]["quantity"], 4);
        assert!(invalid[0]["data"]["quantity"].is_null());
        f.apply(&event(4, "/account_observation", baseline(5)), "R")
            .unwrap();
        assert_eq!(
            Derivation::new(&request(f.result())).unwrap().results()[0]["data"]["quantity"],
            5.0
        );
    }
    #[test]
    fn query_trade_fences_are_as_of_each_query_and_resume_keeps_push_fences() {
        let request = json!({
            "recording":"R","through_seq":8,"cutoff_seq":8,"cutoffs":[4,8],
            "subjects":[{"id":1,"kind":"trade","key":"T"}], "orders":[{"key":r#"["S","O"]"#}]
        });
        let mut batch = Batch::new(serde_json::from_value(request).unwrap()).unwrap();
        let trade = json!({"trade_key":"T","identity_quality":"stable","symbol":"S","order_id":"O","quantity":2});
        batch.apply(&event(3, "/trade", trade)).unwrap();
        let owner = json!({"trade_key":"T","identity_quality":"stable","execution_id":"E"});
        batch.apply(&event(6, "/trade", owner)).unwrap();
        let mut order = fold("order", r#"["S","O"]"#);
        let mut fences = batch.fences();
        for fence in &mut fences {
            fence["last_fact_seq"] = fence["orders"][0]["last_fact_seq"].take();
        }
        order.subject.aux = json!({"trade_fences":fences});
        let mut data =
            json!({"symbol":"S","order_id":"O","sync_generation":1,"status":"new","quantity":4});
        order.apply(&event(1, "/order", data.clone()), "R").unwrap();
        data["status"] = json!("canceled");
        data["query_basis"] = json!({"recording_id":"R","start_seq":2,"request_revision":1});
        order.apply(&event(4, "/order", data.clone()), "R").unwrap();
        assert_eq!(order.result()["data"]["status"], "new");
        let mut resumed: Fold = serde_json::from_value(json!(order)).unwrap();
        data["status"] = json!("filled");
        data["query_basis"] = json!({"recording_id":"R","start_seq":5,"request_revision":2});
        resumed.apply(&event(8, "/order", data), "R").unwrap();
        assert_eq!(resumed.result()["data"]["status"], "filled");
    }
}
